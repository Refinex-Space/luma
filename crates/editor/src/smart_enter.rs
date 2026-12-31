use crate::{
    Editor,
    actions::{CompleteStatement, NewlineBelow},
    java_braces::BlockLayout,
};
use gpui::{App, Context, Window};
use language::{BufferSnapshot, Grammar, HighlightSource, Node, ParseStatus, Point};
use multi_buffer::MultiBufferOffset;
use std::ops::Range;
use util::ResultExt as _;

#[cfg(test)]
mod tests;

// Only reparse the candidate statement. Recovery nodes can span an entire
// unfinished file, and this command runs on the input thread.
const MAX_STATEMENT_BYTES: usize = 4096;

#[derive(Clone, Copy, PartialEq)]
enum StatementKind {
    Branch,
    Field,
    Statement,
}

struct Insertion {
    offset: usize,
    text: String,
    caret: usize,
}

impl Editor {
    pub(crate) fn complete_statement(
        &mut self,
        _: &CompleteStatement,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.read_only(cx) || !self.mode().is_full() {
            return;
        }

        let Some(insertion) = self.statement_insertion(cx) else {
            self.newline_below(&NewlineBelow, window, cx);
            return;
        };
        self.finalize_last_transaction(cx);
        self.transact(window, cx, |editor, window, cx| {
            let offset = MultiBufferOffset(insertion.offset);
            editor.edit([(offset..offset, insertion.text)], cx);
            let caret = MultiBufferOffset(insertion.caret);
            editor.change_selections(Default::default(), window, cx, |selections| {
                selections.select_ranges([caret..caret]);
            });
        });
        self.finalize_last_transaction(cx);
    }

    fn statement_insertion(&self, cx: &mut App) -> Option<Insertion> {
        if self.selections.count() != 1 {
            return None;
        }
        let selection = self.selections.newest_adjusted(&self.display_snapshot(cx));
        let buffer = self.buffer().read(cx).as_singleton()?;
        let buffer = buffer.read(cx);
        if !selection.is_empty() || *buffer.parse_status().borrow() != ParseStatus::Idle {
            return None;
        }
        complete(&buffer.snapshot(), selection.head(), cx)
    }
}

fn complete(buffer: &BufferSnapshot, caret: Point, cx: &App) -> Option<Insertion> {
    let language = buffer.language()?;
    let name = language.name();
    let name = name.as_ref();
    if !matches!(name, "Java" | "Rust" | "TypeScript" | "TSX") {
        return None;
    }
    let start = buffer.point_to_offset(Point::new(caret.row, 0));
    let length = buffer.line_len(caret.row) as usize;
    if length > MAX_STATEMENT_BYTES {
        return None;
    }
    let line = buffer
        .text_for_range(start..start + length)
        .collect::<String>();
    let indent = line.len() - line.trim_start_matches([' ', '\t']).len();
    let begin = start + indent;
    let layer = buffer.syntax_layer_at(begin)?;
    let root = layer.node();
    if layer.language != language || root.has_changes() {
        return None;
    }
    let cursor = buffer.point_to_offset(caret);
    let mut end = start + line.trim_end().len();
    if begin >= end || cursor < begin {
        return None;
    }
    let tail = root.descendant_for_byte_range(end - 1, end)?;
    if let Some(comment) = ancestors(tail).find(|node| is_comment(node.kind())) {
        if cursor > comment.start_byte() || comment.start_byte() <= begin {
            return None;
        }
        end = start + line.get(..comment.start_byte() - start)?.trim_end().len();
    }

    let range = if name == "Java" {
        java_call_range(buffer, root, caret.row, start..start + length, begin..end)?
    } else {
        begin..end
    };
    let (begin, end) = (range.start, range.end);
    let token = root.descendant_for_byte_range(begin, begin + 1)?;
    let kind = statement_kind(token, range, name)?;
    let code = buffer.text_for_range(begin..end).collect::<String>();
    if name == "Java" && code == "return" && !allows_empty_return(token) {
        return None;
    }
    let block = kind == StatementKind::Branch;
    let already_empty = block && code.ends_with("{}");
    let terminated = code.ends_with(';');
    let target = if already_empty {
        end - 1
    } else {
        end - usize::from(terminated)
    };
    if cursor < target
        && !code
            .get(cursor - begin..target - begin)?
            .chars()
            .all(|ch| ch.is_whitespace() || matches!(ch, ')' | ']' | '{'))
    {
        return None;
    }
    let next = buffer
        .chars_at(end.max(start + length))
        .take(MAX_STATEMENT_BYTES)
        .find(|ch| !ch.is_whitespace());
    if block {
        // Never insert an empty body in front of an existing branch.
        if terminated
            || begin < start
            || end != start + line.trim_end().len()
            || (!already_empty && next.is_some_and(|ch| ch != '}'))
        {
            return None;
        }
    } else if next.is_some_and(|ch| ".,)];+-*/%?:&|^=><".contains(ch)) {
        return None;
    }

    let mut text = missing_delimiters(root, begin, &code)?;
    let grammar = language.grammar()?;
    if block {
        let padding = line.get(..indent)?;
        let layout = (name == "Java" && !already_empty)
            .then(|| BlockLayout::new(buffer, begin, padding, false, cx));
        if let Some(layout) = &layout
            && let Some(insertion) = empty_condition(token.kind(), &code, end, layout)
        {
            return Some(insertion);
        }
        let candidate = if already_empty {
            code
        } else {
            format!("{code}{text} {{}}")
        };
        if !is_statement(grammar, name, &candidate, kind) {
            return None;
        }
        if let Some(layout) = &layout {
            text.push_str(&layout.opening);
            text.push('\n');
            text.push_str(&layout.body_indent);
        } else {
            if !already_empty {
                text.push_str(" {");
            }
            text.push('\n');
            text.push_str(padding);
            text.extend(buffer.language_indent_size_at(caret, cx).chars());
        }
        let caret = target + text.len();
        text.push('\n');
        text.push_str(
            layout
                .as_ref()
                .map_or(padding, |layout| layout.closing_indent.as_str()),
        );
        if !already_empty {
            text.push('}');
        }
        return Some(Insertion {
            offset: target,
            text,
            caret,
        });
    }

    if !terminated && matches!(name, "Java" | "Rust") {
        text.push(';');
    }
    if text.is_empty() {
        return None;
    }
    let (before, after) = code.split_at_checked(target - begin)?;
    let candidate = format!("{before}{text}{after}");
    if !is_statement(grammar, name, &candidate, kind) {
        return None;
    }
    Some(Insertion {
        offset: target,
        caret: end + text.len(),
        text,
    })
}

fn java_call_range(
    buffer: &BufferSnapshot,
    root: Node<'_>,
    row: u32,
    line: Range<usize>,
    mut span: Range<usize>,
) -> Option<Range<usize>> {
    // A wrapped call can have its argument under the caret but its opening
    // and closing delimiters on adjacent rows. Reuse the closing tokens.
    if row > 0 {
        let previous = buffer.point_to_offset(Point::new(row - 1, 0));
        if span.end - previous <= MAX_STATEMENT_BYTES {
            let prefix = buffer
                .text_for_range(previous..line.start)
                .collect::<String>();
            let prefix = prefix.trim_end();
            if prefix.ends_with('(') {
                let open = previous + prefix.len() - 1;
                if root.descendant_for_byte_range(open, open + 1)?.kind() != "(" {
                    return None;
                }
                span.start = previous + prefix.len() - prefix.trim_start().len();
            }
        }
    }
    if row < buffer.max_point().row && span.end == line.end {
        let next_start = line.end + 1;
        let next_end = next_start + buffer.line_len(row + 1) as usize;
        if next_end - span.start <= MAX_STATEMENT_BYTES {
            let next = buffer
                .text_for_range(next_start..next_end)
                .collect::<String>();
            if !next.trim().is_empty() && next.trim().chars().all(|ch| matches!(ch, ')' | ']')) {
                span.end = next_start + next.trim_end().len();
            }
        }
    }
    Some(span)
}

fn statement_kind(token: Node<'_>, range: Range<usize>, language: &str) -> Option<StatementKind> {
    for node in ancestors(token) {
        match node.kind() {
            "block" | "constructor_body" | "statement_block" | "program" | "source_file" => break,
            "class_body" | "enum_body" | "interface_body" => {
                return (language == "Java").then_some(StatementKind::Field);
            }
            "line_comment" | "block_comment" | "comment" | "string_literal" | "string"
            | "template_string" | "raw_string_literal" | "text_block" => return None,
            _ if !node.has_error()
                && (node.start_byte() < range.start || node.end_byte() > range.end) =>
            {
                return None;
            }
            _ => {}
        }
    }
    Some(if matches!(token.kind(), "if" | "while" | "for") {
        StatementKind::Branch
    } else {
        StatementKind::Statement
    })
}

fn allows_empty_return(token: Node<'_>) -> bool {
    // A lambda may have a different return type than its enclosing method.
    for node in ancestors(token) {
        match node.kind() {
            "constructor_body" => return true,
            "lambda_expression" => return false,
            "method_declaration" => {
                return node
                    .child_by_field_name("type")
                    .is_some_and(|ty| ty.kind() == "void_type");
            }
            _ => {}
        }
    }
    false
}

fn empty_condition(
    keyword: &str,
    code: &str,
    end: usize,
    layout: &BlockLayout,
) -> Option<Insertion> {
    if !matches!(keyword, "if" | "while") {
        return None;
    }
    // The condition is still unresolved. Put the caret there instead of
    // inventing an expression or jumping straight into the empty body.
    let (closing, caret) = match code.strip_prefix(keyword)?.trim() {
        "" => (" ()", end + 2),
        "(" => (")", end),
        "()" => ("", end - 1),
        _ => return None,
    };
    Some(Insertion {
        offset: end,
        text: format!("{closing}{}\n{}}}", layout.opening, layout.closing_indent),
        caret,
    })
}

fn ancestors(node: Node<'_>) -> impl Iterator<Item = Node<'_>> {
    std::iter::successors(Some(node), |node| node.parent())
}

fn is_comment(kind: &str) -> bool {
    matches!(kind, "line_comment" | "block_comment" | "comment")
}

fn missing_delimiters(root: Node<'_>, start: usize, code: &str) -> Option<String> {
    let mut expected = Vec::new();
    for (index, ch) in code
        .char_indices()
        .filter(|(_, ch)| matches!(ch, '(' | ')' | '[' | ']'))
    {
        let offset = start + index;
        let token = root.descendant_for_byte_range(offset, offset + 1)?;
        // Punctuation inside comments and strings belongs to a different token.
        match token.kind() {
            "(" => expected.push(')'),
            "[" => expected.push(']'),
            ")" | "]" if expected.pop() != Some(ch) => return None,
            _ => {}
        }
    }
    Some(expected.into_iter().rev().collect())
}

fn is_statement(grammar: &Grammar, language: &str, code: &str, kind: StatementKind) -> bool {
    let (prefix, suffix) = match language {
        "Java" if kind == StatementKind::Field => ("class A { ", " }"),
        "Java" => ("class A { void run() { ", " } }"),
        "Rust" => ("fn run() { ", " }"),
        _ => ("function run() { ", " }"),
    };
    let source = format!("{prefix}{code}{suffix}");
    let Some(tree) = HighlightSource::parse(source.as_str(), grammar).log_err() else {
        return false;
    };
    let root = tree.root_node();
    let range = prefix.len()..prefix.len() + code.len();
    let Some(node) = root.named_descendant_for_byte_range(range.start, range.end) else {
        return false;
    };
    if root.has_error() || node.byte_range() != range {
        return false;
    }
    if kind == StatementKind::Branch {
        return matches!(
            node.kind(),
            "if_statement"
                | "while_statement"
                | "for_statement"
                | "enhanced_for_statement"
                | "if_expression"
                | "while_expression"
                | "for_expression"
        );
    }
    match (language, node.kind()) {
        ("Java", "field_declaration") => true,
        ("Java", "expression_statement") => node.named_child(0).is_some_and(|expression| {
            matches!(
                expression.kind(),
                "method_invocation"
                    | "object_creation_expression"
                    | "assignment_expression"
                    | "update_expression"
            )
        }),
        (
            "Java",
            "local_variable_declaration"
            | "return_statement"
            | "throw_statement"
            | "break_statement"
            | "continue_statement"
            | "assert_statement",
        ) => true,
        ("Rust", "let_declaration") => node.child_by_field_name("value").is_some(),
        (
            "TypeScript" | "TSX",
            "lexical_declaration"
            | "variable_declaration"
            | "call_expression"
            | "return_statement"
            | "expression_statement",
        ) => true,
        _ => false,
    }
}
