use super::{Source, TypeItem, method_hierarchy::Members};
use anyhow::Result;
use gpui::{AppContext as _, AsyncWindowContext, SharedString};
use language::{Bias, point_from_lsp, point_to_lsp};
use serde_json::{Value, json};
use std::collections::{BTreeMap, VecDeque};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Kind {
    Class,
    Method,
    Constructor,
    SuperCall,
    Delegation,
    Functional,
    MethodReference(Option<lsp::Position>),
    Ineligible,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Declaration {
    pub kind: Kind,
    pub position: lsp::Position,
    pub owner: Option<lsp::Position>,
}

fn offset(snapshot: &language::BufferSnapshot, position: lsp::Position) -> Option<usize> {
    let point = point_from_lsp(position);
    (snapshot.clip_point_utf16(point, Bias::Left) == point.0)
        .then(|| snapshot.point_utf16_to_offset(point.0))
}

fn reference_type(node: language::Node<'_>) -> Option<usize> {
    let mut expression = node;
    let mut expected = None;
    while let Some(parent) = expression.parent() {
        match parent.kind() {
            "parenthesized_expression" => expression = parent,
            "cast_expression" => {
                expected = parent.child_by_field_name("type");
                break;
            }
            "variable_declarator" => {
                expected = parent
                    .parent()
                    .and_then(|scope| scope.child_by_field_name("type"));
                break;
            }
            "return_statement" => {
                let mut enclosing = parent;
                while let Some(scope) = enclosing.parent() {
                    if matches!(scope.kind(), "lambda_expression" | "class_body") {
                        break;
                    }
                    if scope.kind() == "method_declaration" {
                        expected = scope.child_by_field_name("type");
                        break;
                    }
                    enclosing = scope;
                }
                break;
            }
            _ => break,
        }
    }
    expected.and_then(|mut ty| {
        if ty.kind() == "generic_type" {
            ty = ty.named_child(0)?;
        }
        if ty.kind() == "scoped_type_identifier" {
            ty = ty.named_child(ty.named_child_count().checked_sub(1)?.try_into().ok()?)?;
        }
        (ty.kind() == "type_identifier").then(|| ty.start_byte())
    })
}

fn syntax_declaration(
    snapshot: &language::BufferSnapshot,
    position: lsp::Position,
) -> Option<Declaration> {
    let at = offset(snapshot, position)?;
    let mut node = snapshot.syntax_ancestor(at..at)?;
    let point = |byte| point_to_lsp(snapshot.offset_to_point_utf16(byte));
    let mut target = None;
    loop {
        match node.kind() {
            "lambda_expression" | "method_reference" if target.is_none() => {
                let separator = if node.kind() == "lambda_expression" {
                    "->"
                } else {
                    "::"
                };
                let token = (0..node.child_count())
                    .filter_map(|index| node.child(index))
                    .find(|child| child.kind() == separator)?;
                let kind = if separator == "->" {
                    Kind::Functional
                } else {
                    let position = reference_type(node).map(point);
                    Kind::MethodReference(position)
                };
                target = Some(Declaration {
                    kind,
                    position: point(token.start_byte()),
                    owner: None,
                });
            }
            "method_declaration"
            | "constructor_declaration"
            | "compact_constructor_declaration"
                if target.is_none() =>
            {
                let name = node.child_by_field_name("name")?;
                let mut declaration = Declaration {
                    kind: Kind::Method,
                    position: point(name.start_byte()),
                    owner: None,
                };
                if node.kind() != "method_declaration" {
                    declaration.kind = Kind::Constructor;
                    let body = node.child_by_field_name("body")?;
                    if body.is_missing() || body.has_error() {
                        return None;
                    }
                    if let Some(invocation) = (0..body.named_child_count())
                        .filter_map(|index| body.named_child(u32::try_from(index).ok()?))
                        .find(|child| child.kind() == "explicit_constructor_invocation")
                        && let Some(constructor) = invocation.child_by_field_name("constructor")
                    {
                        declaration.kind = match constructor.kind() {
                            "this" => Kind::Delegation,
                            "super" => Kind::SuperCall,
                            _ => return None,
                        };
                        declaration.position = point(constructor.start_byte());
                    }
                } else if let Some(modifiers) = node
                    .named_child(0)
                    .filter(|child| child.kind() == "modifiers")
                    && (0..modifiers.child_count())
                        .filter_map(|i| modifiers.child(i))
                        .any(|child| {
                            // The Orchard grammar wraps access tokens in a
                            // visibility node, while tree-sitter-java exposes the token.
                            matches!(child.kind(), "private" | "static")
                                || (child.byte_range().len() <= 7
                                    && matches!(
                                        snapshot
                                            .text_for_range(child.byte_range())
                                            .collect::<String>()
                                            .as_str(),
                                        "private" | "static"
                                    ))
                        })
                {
                    declaration.kind = Kind::Ineligible;
                }
                target = Some(declaration);
            }
            "class_declaration"
            | "interface_declaration"
            | "enum_declaration"
            | "record_declaration"
            | "annotation_type_declaration" => {
                let owner = point(node.child_by_field_name("name")?.start_byte());
                let mut declaration = target.unwrap_or(Declaration {
                    kind: Kind::Class,
                    position: owner,
                    owner: Some(owner),
                });
                declaration.owner = Some(owner);
                return Some(declaration);
            }
            _ => {}
        }
        node = node.parent()?;
    }
}

fn skip_trivia(mut source: &str) -> Option<&str> {
    loop {
        source = source.trim_start_matches([' ', '\t', '\n', '\r', '\x0c']);
        if let Some(comment) = source.strip_prefix("/*") {
            source = comment.split_once("*/")?.1;
        } else if let Some(comment) = source.strip_prefix("//") {
            source = comment.split_once(['\n', '\r'])?.1;
        } else {
            return Some(source);
        }
    }
}

fn after_quote(text: &str, quote: char) -> Option<&str> {
    if quote == '"' && text.starts_with("\"\"") {
        return None;
    }
    let mut quoted = text.char_indices();
    while let Some((at, ch)) = quoted.next() {
        if ch == '\\' {
            quoted.next()?;
        } else if ch == quote {
            return text.get(at + ch.len_utf8()..);
        } else if ch == '\n' {
            return None;
        }
    }
    None
}

fn eligible_header(mut header: &str) -> Option<bool> {
    // DocumentSymbol does not carry Java modifiers. Inspect only the span
    // before the selected identifier, excluding comments and annotation values.
    if header.contains("\\u") {
        return None;
    }
    loop {
        header = skip_trivia(header)?;
        let Some(ch) = header.chars().next() else {
            return Some(true);
        };
        let rest = header.get(ch.len_utf8()..)?;
        if matches!(ch, '"' | '\'') {
            header = after_quote(rest, ch)?;
        } else if ch.is_alphanumeric() || matches!(ch, '_' | '$') {
            let remaining =
                rest.trim_start_matches(|c: char| c.is_alphanumeric() || matches!(c, '_' | '$'));
            if matches!(
                header.get(..header.len() - remaining.len())?,
                "private" | "static"
            ) {
                return Some(false);
            }
            header = remaining;
        } else {
            header = rest;
        }
    }
}

fn constructor_dispatch(prefix: &str) -> Option<(Kind, usize)> {
    // Without the grammar, only a proven empty body implies super().
    // An annotation can contain braces, and Java permits constructor
    // prologues. Don't infer an overload from an uncertain first token.
    // A Java Unicode escape can change the token stream before comments are
    // recognized. Earlier complete tokens still have their original offsets.
    let prefix = prefix.split_once("\\u").map_or(prefix, |(safe, _)| safe);
    let mut rest = prefix;
    let mut depth = 0usize;
    let mut signature = false;
    loop {
        rest = skip_trivia(rest)?;
        let ch = rest.chars().next()?;
        rest = rest.get(ch.len_utf8()..)?;
        match ch {
            '(' => {
                depth += 1;
                signature = true;
            }
            ')' => depth = depth.checked_sub(1)?,
            '{' if depth == 0 && signature => break,
            '}' | ';' if depth == 0 => return None,
            '"' | '\'' => rest = after_quote(rest, ch)?,
            _ => {}
        }
    }
    let body = skip_trivia(rest)?;
    if body.starts_with('}') {
        return Some((Kind::Constructor, 0));
    }
    for (keyword, kind) in [("super", Kind::SuperCall), ("this", Kind::Delegation)] {
        if let Some(arguments) = body.strip_prefix(keyword)
            && skip_trivia(arguments)?.starts_with('(')
        {
            return Some((kind, prefix.len() - body.len()));
        }
    }
    None
}

fn enclosing_symbol(
    symbols: Vec<Value>,
    position: lsp::Position,
) -> Option<(lsp::Range, Declaration)> {
    let mut pending = VecDeque::from_iter(symbols.into_iter().map(|symbol| (symbol, None)));
    let mut result: Option<(lsp::Range, Declaration)> = None;
    let mut remaining = 8192usize;
    while let Some((mut symbol, owner)) = pending.pop_front() {
        remaining = remaining.checked_sub(1)?;
        let range: lsp::Range = serde_json::from_value(symbol.get_mut("range")?.take()).ok()?;
        if !(range.start..range.end).contains(&position) {
            continue;
        }
        let selection: lsp::Range =
            serde_json::from_value(symbol.get_mut("selectionRange")?.take()).ok()?;
        if !(range.start <= selection.start
            && selection.start < selection.end
            && selection.end <= range.end)
        {
            return None;
        }
        let kind = match symbol["kind"].as_u64()? {
            5 | 10 | 11 | 23 => Some(Kind::Class),
            6 => Some(Kind::Method),
            9 => Some(Kind::Constructor),
            _ => None,
        };
        let owner = if kind == Some(Kind::Class) {
            Some(selection.start)
        } else {
            owner
        };
        if let Some(kind) = kind {
            if let Some((parent, _)) = result
                && (range.start < parent.start || range.end > parent.end || range == parent)
            {
                return None;
            }
            result = Some((
                range,
                Declaration {
                    kind,
                    position: selection.start,
                    owner,
                },
            ));
        }
        if let Some(Value::Array(children)) = symbol.get_mut("children").map(Value::take) {
            pending.extend(children.into_iter().map(|child| (child, owner)));
        }
    }
    result
}

pub(super) fn unique_member(
    mut pending: Vec<Value>,
    owner: &TypeItem,
    constructor: bool,
) -> Option<lsp::Range> {
    let mut result = None;
    let mut remaining = 8192usize;
    while let Some(mut node) = pending.pop() {
        remaining = remaining.checked_sub(1)?;
        let selection: lsp::Range =
            serde_json::from_value(node.get("selectionRange")?.clone()).ok()?;
        let Some(Value::Array(children)) = node.get_mut("children").map(Value::take) else {
            continue;
        };
        if selection != owner.selection {
            pending.extend(children);
            continue;
        }
        for member in children {
            if constructor {
                if member["kind"] != 9 || !member["name"].as_str()?.ends_with("()") {
                    continue;
                }
            } else if member["kind"] != 6 {
                continue;
            }
            if result.is_some() {
                return None;
            }
            let selection: lsp::Range =
                serde_json::from_value(member.get("selectionRange")?.clone()).ok()?;
            let range: lsp::Range = serde_json::from_value(member.get("range")?.clone()).ok()?;
            if selection.start >= selection.end
                || range.start > selection.start
                || range.end < selection.end
            {
                return None;
            }
            result = Some(selection);
        }
    }
    result
}

pub(super) fn method_signatures(
    mut symbols: Vec<Value>,
) -> BTreeMap<(lsp::Position, lsp::Position), Option<SharedString>> {
    let mut declarations = BTreeMap::new();
    for _ in 0..8192 {
        let Some(mut symbol) = symbols.pop() else {
            break;
        };
        if symbol["kind"] == 6
            && let Some(selection) = symbol
                .get("selectionRange")
                .and_then(|value| serde_json::from_value::<lsp::Range>(value.clone()).ok())
            && let Some(signature) = symbol["name"].as_str()
            && signature.len() <= 256
            && signature.ends_with(')')
            && signature
                .chars()
                .all(|c| c.is_alphanumeric() || "_.$[]()?,<> &".contains(c))
        {
            declarations
                .entry((selection.start, selection.end))
                .and_modify(|current| *current = None)
                .or_insert_with(|| Some(signature.to_owned().into()));
        }
        if let Some(Value::Array(children)) = symbol.get_mut("children").map(Value::take) {
            symbols.extend(children);
        }
    }
    declarations
}

impl Source {
    pub(super) async fn declaration_at(
        &self,
        mut position: lsp::Position,
        cx: &mut AsyncWindowContext,
    ) -> Result<Option<Declaration>> {
        // Interface methods end in a semicolon. While the caret is just
        // after it the enclosing syntax node is already the interface.
        if let Some(start) = offset(&self.snapshot, position)
            && self.snapshot.reversed_chars_at(start).next() == Some(';')
            && self
                .snapshot
                .chars_at(start)
                .next()
                .is_none_or(char::is_whitespace)
        {
            position.character = position.character.saturating_sub(1);
        }
        if let Some(input) = syntax_declaration(&self.snapshot, position) {
            return Ok(Some(input));
        }
        // The Java grammar may still be loading. Ask JDT for the enclosing
        // declaration, not for the symbol of a nested call at the caret.
        let items = self
            .wire::<Members>(
                json!({"textDocument":{"uri":self.query.symbol().uri()}}),
                cx,
            )
            .await?;
        let Some((range, mut declaration)) = cx
            .background_spawn(async move { enclosing_symbol(items, position) })
            .await
        else {
            return Ok(None);
        };
        if let Some(start) = offset(&self.snapshot, position) {
            let at_cursor = self.snapshot.chars_at(start).take(2).collect::<String>();
            if at_cursor == "->" || at_cursor == "::" {
                declaration.kind = if at_cursor == "::" {
                    Kind::MethodReference(None)
                } else {
                    Kind::Functional
                };
                declaration.position = position;
                return Ok(Some(declaration));
            }
        }
        if declaration.kind == Kind::Method {
            let (Some(start), Some(end)) = (
                offset(&self.snapshot, range.start),
                offset(&self.snapshot, declaration.position),
            ) else {
                return Ok(None);
            };
            if end <= start || end - start > 16384 {
                return Ok(None);
            }
            let header = self.snapshot.text_for_range(start..end).collect::<String>();
            match eligible_header(&header) {
                Some(true) => {}
                Some(false) => declaration.kind = Kind::Ineligible,
                None => return Ok(None),
            }
        }
        if declaration.kind == Kind::Constructor {
            let (Some(start), Some(end)) = (
                offset(&self.snapshot, declaration.position),
                offset(&self.snapshot, range.end),
            ) else {
                return Ok(None);
            };
            let prefix = self
                .snapshot
                .text_for_range(start..end)
                .flat_map(str::chars)
                .take(4096)
                .collect::<String>();
            let Some((kind, relative)) = constructor_dispatch(&prefix) else {
                return Ok(None);
            };
            declaration.kind = kind;
            declaration.position =
                point_to_lsp(self.snapshot.offset_to_point_utf16(start + relative));
        }
        Ok(Some(declaration))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn method_hierarchy_headers_exclude_modifiers_but_not_annotation_arguments() {
        assert_eq!(
            eligible_header(r#"/** private */ @Label("static") public T "#),
            Some(true)
        );
        assert_eq!(eligible_header("/* secure */ private Object "), Some(false));
        assert_eq!(
            eligible_header("public /* example */ static<T> T "),
            Some(false)
        );
        assert_eq!(
            eligible_header("@Flag(value='s') protected staticType "),
            Some(true)
        );
        assert_eq!(eligible_header("public /*"), None);
        assert_eq!(eligible_header("pr\\u0069vate int "), None);
    }

    #[test]
    fn go_to_super_constructor_comments_cannot_select_the_no_arg_overload() {
        for (source, keyword, kind) in [
            ("Child() { /* note */ super(1); }", "super", Kind::SuperCall),
            (
                r#"Child() { super(1); } String marker = "\u0041";"#,
                "super",
                Kind::SuperCall,
            ),
            (r#"Child() { this("\u0041"); }"#, "this", Kind::Delegation),
            (
                "Child() { super /* argument */ (1); }",
                "super",
                Kind::SuperCall,
            ),
            (
                "Child(int n) { // normalize\n this /* count */ (n+1); }",
                "this",
                Kind::Delegation,
            ),
            (
                "Child(@Tags({1,2}) int count) throws Failure { /* block */ super(count); }",
                "super",
                Kind::SuperCall,
            ),
        ] {
            assert_eq!(
                constructor_dispatch(source),
                Some((kind, source.find(keyword).expect("keyword")))
            );
        }
        assert_eq!(
            constructor_dispatch("Child() { /* only a comment */ }"),
            Some((Kind::Constructor, 0))
        );
        assert_eq!(
            constructor_dispatch(r#"Child() {} String marker = "\u0041";"#),
            Some((Kind::Constructor, 0))
        );
        for incomplete in [
            "Child() { /*",
            "Child() {",
            "Child() { validate(); super(1); }",
            r"Child() { \u0073uper(1); }",
            r"Child() { // \u000a super(1);
            }",
            r"Child() { super /* \u002a/ (2); */ (1); }",
        ] {
            assert!(constructor_dispatch(incomplete).is_none(), "{incomplete}");
        }
    }
}
