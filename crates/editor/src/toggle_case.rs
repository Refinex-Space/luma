use crate::{Editor, actions::ToggleCase};
use gpui::{Context, Window};
use language::BufferSnapshot;
use std::ops::Range;

impl Editor {
    pub fn toggle_case(&mut self, _: &ToggleCase, window: &mut Window, cx: &mut Context<Self>) {
        if !self.mode().is_full() || self.read_only(cx) {
            return;
        }
        let snapshot = self.display_snapshot(cx);
        let buffer = &snapshot.buffer;
        let mut ranges = Vec::new();
        let mut lower = false;
        for selection in self.text_transform_ranges(&snapshot) {
            let Some((document, range)) = buffer.range_to_buffer_range(selection.range()) else {
                return;
            };
            if !document.capability.editable()
                || buffer.excerpt_containing(selection.range()).is_none()
            {
                return;
            }
            let text = document.text_for_range(range.clone()).collect::<String>();
            if text.len() != selection.end.0 - selection.start.0 {
                return;
            }
            let escapes = protected_escapes(document, range, &text);
            let lowercase = convert(&text, &escapes, str::to_lowercase);
            let lowercase = (lowercase != text).then_some(lowercase);
            lower |= lowercase.is_some();
            ranges.push((selection, text, escapes, lowercase));
        }

        let changes = ranges
            .into_iter()
            .map(|(selection, text, escapes, lowercase)| {
                let replacement = if lower {
                    lowercase
                } else {
                    let uppercase = convert(&text, &escapes, str::to_uppercase);
                    (uppercase != text).then_some(uppercase)
                };
                (selection, replacement)
            });
        self.finalize_last_transaction(cx);
        self.apply_text_transform(buffer, changes, window, cx);
        self.finalize_last_transaction(cx);
    }
}

fn convert(text: &str, escapes: &[Range<usize>], case: fn(&str) -> String) -> String {
    if escapes.is_empty() {
        return case(text);
    }
    let mut output = String::with_capacity(text.len());
    let mut from = 0;
    for escape in escapes {
        let (Some(editable), Some(literal)) =
            (text.get(from..escape.start), text.get(escape.clone()))
        else {
            return text.to_string();
        };
        output.push_str(&case(editable));
        output.push_str(literal);
        from = escape.end;
    }
    let Some(tail) = text.get(from..) else {
        return text.to_string();
    };
    output.push_str(&case(tail));
    output
}

fn protected_escapes(
    document: &BufferSnapshot,
    range: Range<usize>,
    text: &str,
) -> Vec<Range<usize>> {
    let mut escapes = Vec::new();
    let java = document
        .language()
        .is_some_and(|language| language.name() == "Java");
    // Only the escape containing the left boundary can start before the
    // selection. Avoid rescanning a long string from its opening quote for every caret.
    let first = if java {
        java_escape_start(document, range.start).unwrap_or(range.start)
    } else {
        range.start
    };
    let mut scanned = first;
    for at in std::iter::once(first).chain(
        text.match_indices('\\')
            .map(|(offset, _)| range.start + offset),
    ) {
        if at < scanned || at >= range.end {
            continue;
        }
        let token = document.syntax_ancestor(at..at);
        let mut ancestors = std::iter::successors(token, |node| node.parent());
        let span = if java {
            let Some(end) = java_escape_end(document, at) else {
                continue;
            };
            // Java translates Unicode escapes before tokenizing even comments
            // and identifiers. Some grammars reject a repeated 'u' in a valid
            // escape, so only the two-character escapes require a literal.
            if end - at == 2
                && token.is_some()
                && !ancestors.any(|node| {
                    node.is_error()
                        || matches!(
                            node.kind(),
                            "string_literal"
                                | "character_literal"
                                | "text_block"
                                | "escape_sequence"
                        )
                })
            {
                continue;
            }
            at..end
        } else {
            let Some(escape) = ancestors.find(|node| node.kind() == "escape_sequence") else {
                continue;
            };
            escape.byte_range()
        };
        scanned = span.end;
        let start = span.start.max(range.start);
        let end = span.end.min(range.end);
        if start < end {
            escapes.push(start - range.start..end - range.start);
        }
    }
    escapes
}

fn java_escape_start(document: &BufferSnapshot, start: usize) -> Option<usize> {
    let mut before = document.reversed_chars_at(start).peekable();
    let mut prefix = start;
    for _ in 0..4 {
        if before.next_if(char::is_ascii_hexdigit).is_none() {
            break;
        }
        prefix -= 1;
    }
    if prefix < start && before.peek() != Some(&'u') {
        return None;
    }
    while before.next_if_eq(&'u').is_some() {
        prefix -= 1;
    }
    let backslashes = before.take_while(|ch| *ch == '\\').count();
    (backslashes % 2 == 1).then(|| prefix - 1)
}

fn java_escape_end(document: &BufferSnapshot, start: usize) -> Option<usize> {
    let mut chars = document.chars_at(start).peekable();
    chars.next_if_eq(&'\\')?;
    match chars.next()? {
        'b' | 't' | 'n' | 'f' | 'r' | 's' | '\\' | '"' | '\'' => Some(start + 2),
        'u' => {
            let mut end = start + 6;
            while chars.next_if_eq(&'u').is_some() {
                end += 1;
            }
            let mut value = 0;
            for _ in 0..4 {
                value = value * 16 + chars.next()?.to_digit(16)?;
            }
            // A Unicode escape can supply the backslash of a literal escape.
            // Uppercasing the following n, for example, would make it invalid.
            if value == '\\' as u32
                && matches!(chars.next(), Some('b' | 't' | 'n' | 'f' | 'r' | 's'))
            {
                end += 1;
            }
            Some(end)
        }
        _ => None,
    }
}
