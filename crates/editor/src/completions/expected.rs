use language::{BufferSnapshot, Node, ToOffset};
use lsp::{CompletionItem, CompletionItemKind as Kind};
use project::{Completion, CompletionSource};

use super::java;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Language {
    Java,
    Rust,
    TypeScript,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Fit {
    Exact,
    Convertible,
    Unknown,
    Incompatible,
}

pub(super) struct ExpectedType {
    language: Language,
    name: String,
    constructing: bool,
}

fn source(snapshot: &BufferSnapshot, node: Node<'_>) -> Option<String> {
    if node.has_error() || node.is_missing() || node.byte_range().len() > 512 {
        return None;
    }
    Some(snapshot.text_for_range(node.byte_range()).collect())
}

fn result_type(snapshot: &BufferSnapshot, mut statement: Node<'_>) -> Option<String> {
    for _ in 0..24 {
        statement = statement.parent()?;
        match statement.kind() {
            "method_declaration"
            | "function_item"
            | "method_definition"
            | "function_declaration"
            | "local_function_statement" => {
                let ty = statement
                    .child_by_field_name("return_type")
                    .or_else(|| statement.child_by_field_name("type"))?;
                return source(snapshot, ty);
            }
            "lambda_expression"
            | "closure_expression"
            | "arrow_function"
            | "function_expression"
            | "constructor_declaration"
            | "class_body"
            | "async_block" => return None,
            _ => {}
        }
    }
    None
}

fn java_scalar(name: &str) -> Option<&str> {
    Some(match name {
        "Boolean" => "boolean",
        "Byte" => "byte",
        "Short" => "short",
        "Integer" => "int",
        "Long" => "long",
        "Character" => "char",
        "Float" => "float",
        "Double" => "double",
        other if java::primitive(other) => other,
        _ => return None,
    })
}

impl ExpectedType {
    pub(super) fn capture(snapshot: &BufferSnapshot, end: text::Anchor) -> Option<Self> {
        if !end.is_valid(snapshot) {
            return None;
        }
        let offset = end.to_offset(snapshot);
        let language = match snapshot.language_at(offset)?.name().as_ref() {
            "Java" => Language::Java,
            "Rust" => Language::Rust,
            "TypeScript" | "TSX" => Language::TypeScript,
            _ => return None,
        };
        let previous = snapshot.reversed_chars_at(offset).next()?;
        let start = offset.checked_sub(previous.len_utf8())?;
        let mut node = match snapshot.syntax_ancestor(start..offset) {
            Some(node) => node,
            None if language == Language::Java => {
                return Some(Self {
                    name: java::direct_return_type(snapshot, offset)?,
                    language,
                    constructing: false,
                });
            }
            None => return None,
        };
        let mut constructing = false;
        let mut ty = None;
        for _ in 0..16 {
            let field_contains = |field| {
                node.child_by_field_name(field)
                    .is_some_and(|value| value.start_byte() <= start && value.end_byte() >= offset)
            };
            match node.kind() {
                "identifier"
                | "field_identifier"
                | "type_identifier"
                | "this"
                | "parenthesized_expression" => {}
                "method_invocation" if field_contains("name") => {}
                "field_access" if field_contains("field") => {}
                "field_expression" if field_contains("field") => {}
                "member_expression" if field_contains("property") => {}
                "call_expression" if field_contains("function") => {}
                "object_creation_expression" if field_contains("type") => constructing = true,
                "return_statement" | "return_expression" => {
                    ty = result_type(snapshot, node);
                    break;
                }
                "variable_declarator" | "let_declaration" if field_contains("value") => {
                    let declaration = if language == Language::Java {
                        if node.child_by_field_name("dimensions").is_some() {
                            return None;
                        }
                        node.parent()?
                    } else {
                        node
                    };
                    ty = source(snapshot, declaration.child_by_field_name("type")?);
                    break;
                }
                "assignment_expression"
                    if field_contains("right") && language == Language::Java =>
                {
                    let left = node.child_by_field_name("left")?;
                    if left.kind() != "identifier"
                        || node.child_by_field_name("operator")?.kind() != "="
                    {
                        return None;
                    }
                    ty = java::assignment_type(snapshot, node, &source(snapshot, left)?);
                    break;
                }
                "if_statement" | "while_statement" | "do_statement" | "if_expression"
                | "while_expression"
                    if field_contains("condition") && language != Language::TypeScript =>
                {
                    ty = Some(
                        if language == Language::Rust {
                            "bool"
                        } else {
                            "boolean"
                        }
                        .into(),
                    );
                    break;
                }
                // A receiver, nested argument, lambda, arithmetic operand or
                // error recovery node has its own type, unrelated to the outer result.
                _ => return None,
            }
            node = node.parent()?;
        }
        let name = ty?;
        let name = name.trim().trim_start_matches(':').trim();
        if matches!(name, "" | "_" | "var" | "any" | "unknown" | "void" | "()") {
            return None;
        }
        Some(Self {
            language,
            name: name.to_owned(),
            constructing,
        })
    }

    fn result<'a>(&self, item: &'a CompletionItem) -> Option<&'a str> {
        let detail = item
            .detail
            .as_deref()
            .map(str::trim)
            .filter(|detail| detail.len() <= 1024);
        match item.kind? {
            Kind::CLASS | Kind::CONSTRUCTOR if self.constructing => Some(&item.label),
            Kind::METHOD
            | Kind::FUNCTION
            | Kind::FIELD
            | Kind::VARIABLE
            | Kind::PROPERTY
            | Kind::CONSTANT
            | Kind::ENUM_MEMBER
                if !self.constructing =>
            {
                match self.language {
                    Language::Java => item
                        .label_details
                        .as_ref()
                        .and_then(|details| details.description.as_deref())
                        .or_else(|| detail.and_then(|s| s.rsplit_once(" : ").map(|(_, ty)| ty)))
                        .or(detail),
                    Language::Rust => detail.map(|s| s.rsplit_once(" -> ").map_or(s, |(_, ty)| ty)),
                    Language::TypeScript => {
                        detail.map(|s| s.rsplit_once(": ").map_or(s, |(_, ty)| ty))
                    }
                }
            }
            _ => None,
        }
    }

    fn normalized<'a>(&self, name: &'a str) -> &'a str {
        let name = name.trim();
        if self.language == Language::Java {
            name.strip_prefix("java.lang.").unwrap_or(name)
        } else {
            name
        }
    }

    fn classify(&self, actual: &str, kind: Option<Kind>) -> Fit {
        let actual = self.normalized(actual);
        let expected = self.normalized(&self.name);
        if actual == expected {
            return Fit::Exact;
        }
        if self.language == Language::Java {
            if actual == "void" {
                return Fit::Incompatible;
            }
            match (java_scalar(actual), java_scalar(expected)) {
                (Some(value), Some(target)) => {
                    if value == target || (java::primitive(expected) && java::widens(value, target))
                    {
                        return Fit::Convertible;
                    }
                    // Java can implicitly narrow representable integral constants.
                    // A completion label doesn't tell us whether a field is constant.
                    if matches!(actual, "byte" | "char" | "int" | "short")
                        && matches!(target, "byte" | "char" | "short")
                        && !matches!(kind, Some(Kind::METHOD | Kind::FUNCTION))
                    {
                        return Fit::Unknown;
                    }
                    return Fit::Incompatible;
                }
                (Some(_), None) if expected == "String" => return Fit::Incompatible,
                (None, Some(_)) if actual == "String" => return Fit::Incompatible,
                _ => {}
            }
        }
        if self.language == Language::TypeScript
            && matches!(expected, "string" | "number" | "boolean")
            && matches!(actual, "string" | "number" | "boolean" | "void")
        {
            return Fit::Incompatible;
        }
        Fit::Unknown
    }

    pub(super) fn filter(&self, completions: &mut Vec<Completion>) -> Vec<Fit> {
        // Keep provider edits, origin proofs and ordering for uncertain types.
        // Prune proven conflicts before the fuzzy matcher's candidate limit.
        let mut fits = Vec::with_capacity(completions.len());
        completions.retain(|item| {
            let fit = match &item.source {
                CompletionSource::Lsp { lsp_completion, .. } => self
                    .result(lsp_completion)
                    .map_or(Fit::Unknown, |ty| self.classify(ty, lsp_completion.kind)),
                _ => Fit::Unknown,
            };
            if fit == Fit::Incompatible {
                return false;
            }
            fits.push(fit);
            true
        });
        fits
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{AppContext as _, TestAppContext};
    use language::Buffer;
    use std::sync::Arc;

    #[test]
    fn smart_completion_retains_uncertain_types_and_distinguishes_boxing() {
        let classify = |expected: &str, actual: &str, kind| {
            ExpectedType {
                language: Language::Java,
                name: expected.into(),
                constructing: false,
            }
            .classify(actual, Some(kind))
        };
        assert_eq!(
            classify("String", "java.lang.String", Kind::METHOD),
            Fit::Exact
        );
        assert_eq!(
            classify("String", "shop.model.String", Kind::METHOD),
            Fit::Unknown
        );
        assert_eq!(
            classify("String", "boolean", Kind::METHOD),
            Fit::Incompatible
        );
        assert_eq!(classify("long", "Integer", Kind::METHOD), Fit::Convertible);
        assert_eq!(classify("Long", "int", Kind::METHOD), Fit::Incompatible);
        assert_eq!(classify("char", "int", Kind::FIELD), Fit::Unknown);
        assert_eq!(classify("char", "int", Kind::METHOD), Fit::Incompatible);
        assert_eq!(
            classify("List<String>", "ArrayList<String>", Kind::METHOD),
            Fit::Unknown
        );
    }

    #[gpui::test]
    async fn smart_completion_requires_a_direct_expression_in_the_current_scope(
        cx: &mut TestAppContext,
    ) {
        cx.update(|cx| {
            let store = settings::SettingsStore::test(cx);
            cx.set_global(store);
        });
        let java = Arc::new(crate::test::editor_lsp_test_context::java_test_language(
            true,
        ));
        let loading = Arc::new(crate::test::editor_lsp_test_context::java_test_language(
            false,
        ));
        let rust = language::rust_lang();
        let typescript = languages::language(
            "typescript",
            tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
        );
        let mut cases = vec![
            (
                &loading,
                "class X { String fn() { return getˇ; } }",
                Some("String"),
            ),
            (
                &loading,
                "class X { String fn() { return f(getˇ); } }",
                None,
            ),
            (
                &loading,
                "class X { /* String fn() { return getˇ; } */ }",
                None,
            ),
            (
                &loading,
                "class X { String fn() { return getˇ().size(); } }",
                None,
            ),
            (
                &rust,
                "fn name() { let value: usize = getˇ; }",
                Some("usize"),
            ),
            (&rust, "fn name() -> u32 { return getˇ; }", Some("u32")),
            (&rust, "fn name() -> u32 { return getˇ + 2; }", None),
            (&typescript, "const name: string = getˇ;", Some("string")),
            (
                &typescript,
                "function name(): number { return getˇ; }",
                Some("number"),
            ),
            (
                &typescript,
                "function name(): number { return wrap(getˇ); }",
                None,
            ),
        ];
        if java.grammar().is_some() {
            cases.extend([
                (&java, "class X { String title = getˇ; }", Some("String")),
                (
                    &java,
                    "class X { String title() { return this.getˇ(); } }",
                    Some("String"),
                ),
                (
                    &java,
                    "class X { String title() { return getˇ().nested(); } }",
                    None,
                ),
                (
                    &java,
                    "class X { void run() { long size; size = getˇ; } }",
                    Some("long"),
                ),
                (
                    &java,
                    "class X { void run() { if (testˇ) {} } }",
                    Some("boolean"),
                ),
                (&java, "class X { void run() { var title = getˇ; } }", None),
                (
                    &java,
                    "class X { String title() { return method(() -> {return getˇ;}); } }",
                    None,
                ),
            ]);
        }
        for (language, source, expected) in cases {
            let offset = source.find('ˇ').expect("marker");
            let buffer = cx.new(|cx| {
                Buffer::local(source.replace('ˇ', ""), cx).with_language(language.clone(), cx)
            });
            cx.condition(&buffer, |buffer, _| !buffer.is_parsing())
                .await;
            let snapshot = buffer.read_with(cx, |buffer, _| buffer.snapshot());
            let captured = ExpectedType::capture(&snapshot, snapshot.anchor_before(offset));
            assert_eq!(
                captured.as_ref().map(|ty| ty.name.as_str()),
                expected,
                "{source}"
            );
        }
    }
}
