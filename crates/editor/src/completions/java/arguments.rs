use collections::HashMap;
use language::{BufferSnapshot, Node, ToOffset};
use std::cell::OnceCell;

use super::parameters;

// This runs during menu filtering. Don't walk an entire file or parse a second
// syntax tree on the foreground thread when the Java grammar isn't ready yet.
const MAX_INPUT: usize = 4096;

pub(super) struct Arguments {
    pub(super) types: Vec<Option<String>>,
    pub(super) complete: bool,
}

pub(super) fn arguments(snapshot: &BufferSnapshot, end: text::Anchor) -> Option<Arguments> {
    if !end.is_valid(snapshot) {
        return None;
    }
    let mut open = end.to_offset(snapshot);
    let mut suffix = snapshot.chars_at(open).take(MAX_INPUT);
    loop {
        match suffix.next()? {
            '(' => break,
            ch if ch.is_whitespace() => open += ch.len_utf8(),
            _ => return None,
        }
    }
    let syntax = match snapshot.syntax_ancestor(open..open + 1) {
        Some(node) if node.kind() == "(" => Some(node.parent()?),
        node => node,
    };
    let bindings = OnceCell::new();
    let declared = |name: &str| {
        bindings
            .get_or_init(|| scope(snapshot, open, syntax))
            .as_ref()?
            .get(name)
            .cloned()
    };
    if let Some(list) = syntax {
        // A trailing comma can put the entire list under an ERROR node, while
        // a missing ')' may leave a method_invocation with a missing token.
        if list.is_error() {
            // At EOF the error can span the entire class. Only recover a
            // literal opening token attached to a method name in that case.
            if list.start_byte() != open {
                let token = list.descendant_for_byte_range(open, open + 1)?;
                if token.kind() != "(" || token.prev_sibling()?.kind() != "identifier" {
                    return None;
                }
            }
        } else if list.start_byte() != open
            || list.kind() != "argument_list"
            || list.parent()?.kind() != "method_invocation"
        {
            return None;
        }
        if !list.has_error() {
            if list.byte_range().len() > MAX_INPUT {
                return None;
            }
            let mut cursor = list.walk();
            return Some(Arguments {
                types: list
                    .named_children(&mut cursor)
                    .filter(|node| !node.is_extra())
                    .map(|node| expression_type(snapshot, node, &declared))
                    .collect(),
                complete: true,
            });
        }
    }
    let input = snapshot.chars_at(open).take(MAX_INPUT).collect::<String>();
    let arguments = scan(&input, open + input.len() == snapshot.len(), declared)?;
    // A balanced but invalid argument list wasn't merely interrupted by typing.
    (syntax.is_none() || !arguments.complete).then_some(arguments)
}

fn source(snapshot: &BufferSnapshot, node: Node<'_>) -> Option<String> {
    (node.byte_range().len() <= 512 && !node.has_error() && !node.is_missing())
        .then(|| snapshot.text_for_range(node.byte_range()).collect())
}

fn expression_type(
    snapshot: &BufferSnapshot,
    mut node: Node<'_>,
    declared: &impl Fn(&str) -> Option<String>,
) -> Option<String> {
    for _ in 0..8 {
        match node.kind() {
            "parenthesized_expression" => node = node.named_child(0)?,
            "identifier" => return declared(&source(snapshot, node)?),
            "string_literal" => return Some("String".into()),
            "character_literal" => return Some("char".into()),
            "true" | "false" => return Some("boolean".into()),
            "object_creation_expression" | "cast_expression" | "array_creation_expression" => {
                let mut name = source(snapshot, node.child_by_field_name("type")?)?;
                let mut cursor = node.walk();
                for dimensions in node.children_by_field_name("dimensions", &mut cursor) {
                    let mut cursor = dimensions.walk();
                    for token in dimensions.children(&mut cursor) {
                        if token.kind() == "[" {
                            name.push_str("[]");
                        }
                    }
                }
                return Some(name);
            }
            "unary_expression"
            | "decimal_integer_literal"
            | "hex_integer_literal"
            | "octal_integer_literal"
            | "binary_integer_literal"
            | "decimal_floating_point_literal"
            | "hex_floating_point_literal" => {
                return number_type(&source(snapshot, node)?).map(str::to_owned);
            }
            _ => return None,
        }
    }
    None
}

pub(in crate::completions) fn assignment_type(
    snapshot: &BufferSnapshot,
    expression: Node<'_>,
    variable: &str,
) -> Option<String> {
    scope(snapshot, expression.start_byte(), Some(expression))?.remove(variable)
}

fn scope(
    snapshot: &BufferSnapshot,
    open: usize,
    syntax: Option<Node<'_>>,
) -> Option<HashMap<String, String>> {
    let mut bindings = HashMap::default();
    let Some(mut statement) = syntax else {
        let prefix = snapshot
            .reversed_chars_at(open)
            .take(1024)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect::<String>();
        method_parameters(&prefix)?.add_bindings(&mut bindings);
        return Some(bindings);
    };
    // Cross only nodes that can't introduce a shadowing declaration. In
    // particular a field or a lambda parameter might share the same spelling.
    for _ in 0..12 {
        let parent = statement.parent()?;
        match parent.kind() {
            "argument_list"
            | "method_invocation"
            | "return_statement"
            | "expression_statement"
            | "parenthesized_expression" => statement = parent,
            "block" => {
                let mut previous = statement.prev_named_sibling();
                for _ in 0..64 {
                    let Some(local) = previous else { break };
                    if open.saturating_sub(local.start_byte()) > MAX_INPUT {
                        return Some(bindings);
                    }
                    if local.kind() == "local_variable_declaration" {
                        let ty = source(snapshot, local.child_by_field_name("type")?)?;
                        let mut cursor = local.walk();
                        for variable in local.children_by_field_name("declarator", &mut cursor) {
                            if ty != "var" && variable.child_by_field_name("dimensions").is_none() {
                                let name = source(snapshot, variable.child_by_field_name("name")?)?;
                                bindings.entry(name).or_insert_with(|| ty.clone());
                            }
                        }
                    }
                    previous = local.prev_named_sibling();
                }
                if previous.is_none()
                    && let Some(method) = parent.parent()
                    && matches!(
                        method.kind(),
                        "method_declaration" | "constructor_declaration"
                    )
                    && let Some(formals) = method.child_by_field_name("parameters")
                    && let Some(formals) = source(snapshot, formals)
                    && let Some(parameters) = parameters(&formals)
                {
                    parameters.add_bindings(&mut bindings);
                }
                return Some(bindings);
            }
            _ => return None,
        }
    }
    None
}

pub(super) fn identifier(text: &str) -> bool {
    text.starts_with(|ch: char| ch.is_alphabetic() || matches!(ch, '_' | '$'))
        && text
            .chars()
            .all(|ch| ch.is_alphanumeric() || matches!(ch, '_' | '$'))
}

fn method_parameters(prefix: &str) -> Option<super::Parameters<'_>> {
    returning_method(prefix).map(|(_, parameters)| parameters)
}

// Without a parsed scope only a direct first return is unambiguous. Do not
// scan backwards from an arbitrary point that could begin inside a literal.
pub(in crate::completions) fn direct_return_type(
    snapshot: &BufferSnapshot,
    offset: usize,
) -> Option<String> {
    if offset > MAX_INPUT {
        return None;
    }
    let tail: String = snapshot.chars_at(offset).take(96).collect();
    let rest = tail.trim_start();
    let rest = rest.strip_prefix("()").unwrap_or(rest).trim_start();
    if !rest.starts_with([';', '}']) && !(rest.is_empty() && offset + tail.len() == snapshot.len())
    {
        // A chained call or an operator can change the type of the result.
        return None;
    }
    let prefix = snapshot.text_for_range(0..offset).collect::<String>();
    if prefix.contains(['/', '"', '\'', '\\']) {
        return None;
    }
    let (header, _) = returning_method(&prefix)?;
    let mut tokens = header
        .rsplit(['{', '}', ';'])
        .next()?
        .split_whitespace()
        .rev();
    let method = tokens.next()?;
    let ty = tokens.next()?;
    if !identifier(method)
        || !ty.trim_end_matches("[]").split('.').all(identifier)
        || matches!(
            ty,
            "void" | "return" | "new" | "var" | "public" | "private" | "protected"
        )
        || !tokens.all(|word| {
            matches!(
                word,
                "public"
                    | "private"
                    | "protected"
                    | "static"
                    | "synchronized"
                    | "final"
                    | "default"
                    | "strictfp"
            )
        })
    {
        return None;
    }
    Some(ty.to_owned())
}

fn returning_method(prefix: &str) -> Option<(&str, super::Parameters<'_>)> {
    let (header, body) = prefix.rsplit_once('{')?;
    let call = body.trim_start().strip_prefix("return ")?.trim();
    if !call.split('.').all(identifier) {
        return None;
    }
    let (header, formals) = header.trim_end().split_at_checked(header.rfind('(')?)?;
    let method = header.split_whitespace().next_back()?;
    if !identifier(method) || matches!(method, "if" | "while" | "catch" | "for" | "switch") {
        return None;
    }
    Some((header, parameters(formals)?))
}

fn number_type(value: &str) -> Option<&'static str> {
    let value = value.strip_prefix(['-', '+']).unwrap_or(value).trim_start();
    let value = value.replace('_', "");
    if !value.starts_with(|ch: char| ch.is_ascii_digit() || ch == '.') {
        return None;
    }
    let integer = value.strip_suffix(['l', 'L']).unwrap_or(&value);
    let valid = if let Some(hex) = integer
        .strip_prefix("0x")
        .or_else(|| integer.strip_prefix("0X"))
    {
        !hex.is_empty() && hex.chars().all(|ch| ch.is_ascii_hexdigit())
    } else if let Some(bits) = integer
        .strip_prefix("0b")
        .or_else(|| integer.strip_prefix("0B"))
    {
        !bits.is_empty() && bits.chars().all(|ch| matches!(ch, '0' | '1'))
    } else {
        integer.chars().all(|ch| ch.is_ascii_digit())
    };
    if valid {
        return Some(if integer.len() == value.len() {
            "int"
        } else {
            "long"
        });
    }
    value
        .strip_suffix(['f', 'F', 'd', 'D'])
        .unwrap_or(&value)
        .parse::<f64>()
        .ok()?;
    Some(if value.ends_with(['f', 'F']) {
        "float"
    } else {
        "double"
    })
}

fn plain_type(value: &str, declared: &mut impl FnMut(&str) -> Option<String>) -> Option<String> {
    if matches!(value, "true" | "false") {
        return Some("boolean".into());
    }
    for (quote, ty) in [('"', "String"), ('\'', "char")] {
        if let Some(content) = value
            .strip_prefix(quote)
            .and_then(|rest| rest.strip_suffix(quote))
        {
            return (!content.contains(quote)).then(|| ty.into());
        }
    }
    if identifier(value) {
        return declared(value);
    }
    if let Some(array) = value.strip_prefix("new ")
        && let Some((ty, _)) = array.split_once('{')
        && value.ends_with('}')
        && let Some(element) = ty.trim().strip_suffix("[]")
        && element.trim_end_matches("[]").split('.').all(identifier)
    {
        return Some(ty.trim().into());
    }
    number_type(value).map(str::to_owned)
}

pub(super) fn scan(
    input: &str,
    at_end: bool,
    mut declared: impl FnMut(&str) -> Option<String>,
) -> Option<Arguments> {
    let content = input.strip_prefix('(')?;
    let mut chars = content.char_indices().peekable();
    let mut stack = Vec::new();
    let mut types = Vec::new();
    let mut start = None;
    loop {
        let (offset, ch) = chars.next().unwrap_or((content.len(), '\0'));
        if stack.is_empty() && matches!(ch, ',' | ')' | ';' | '\0') {
            let complete = ch == ')';
            if ch == '\0' && (!at_end || offset != content.len()) {
                return None;
            }
            if let Some(start) = start.take() {
                types.push(plain_type(
                    content.get(start..offset)?.trim(),
                    &mut declared,
                ));
            } else if !complete && ch != ',' && !types.is_empty() {
                // An unfinished call ending in a comma has one more slot.
                types.push(None);
            } else if !complete || !types.is_empty() {
                return None;
            }
            if ch != ',' {
                return Some(Arguments { types, complete });
            }
            continue;
        }
        match ch {
            ch if ch.is_whitespace() => continue,
            '/' if chars.next_if(|(_, ch)| *ch == '/').is_some() => {
                chars.find(|(_, ch)| *ch == '\n')?;
                continue;
            }
            '/' if chars.next_if(|(_, ch)| *ch == '*').is_some() => {
                loop {
                    if chars.next()?.1 == '*' && chars.next_if(|(_, ch)| *ch == '/').is_some() {
                        break;
                    }
                }
                continue;
            }
            '"' | '\'' => {
                if ch == '"' && content.get(offset..)?.starts_with("\"\"\"") {
                    return None;
                }
                loop {
                    match chars.next()?.1 {
                        '\\' => {
                            chars.next()?;
                        }
                        '\n' | '\r' => return None,
                        quote if quote == ch => break,
                        _ => {}
                    }
                }
            }
            '(' => stack.push(')'),
            '[' => stack.push(']'),
            '{' => stack.push('}'),
            ')' | ']' | '}' => {
                if stack.pop()? != ch {
                    return None;
                }
            }
            '-' if chars.next_if(|(_, ch)| *ch == '>').is_some() => {}
            // Only a qualified explicit type argument list is unambiguous
            // here. A bare '<' may be a comparison, not a type delimiter.
            '<' if stack.is_empty() => {
                if !content.get(..offset)?.trim_end().ends_with('.') {
                    return None;
                }
                stack.push('>');
            }
            '<' if stack.last() == Some(&'>') => stack.push('>'),
            '>' if stack.last() == Some(&'>') => {
                stack.pop();
                if stack.is_empty() {
                    let (method, _) = content.get(offset + 1..)?.trim_start().split_once('(')?;
                    if !identifier(method.trim_end()) {
                        return None;
                    }
                }
            }
            '>' if stack.is_empty() => return None,
            '\\' | '\0' => return None,
            _ => {}
        }
        start.get_or_insert(offset);
    }
}
