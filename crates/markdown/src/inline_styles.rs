use crate::parser::{MarkdownEvent, MarkdownTag, MarkdownTagEnd};
use std::ops::Range;

/// Pair decorations within the same inline container. A malformed closing tag must never
/// pop a Markdown emphasis style, or leak a style into a subsequent paragraph.
pub(crate) fn resolve(events: &mut Vec<(Range<usize>, MarkdownEvent)>, source: &str) {
    let mut output = Vec::with_capacity(events.len());
    let mut containers: Vec<Vec<(usize, bool)>> = vec![Vec::new()];
    let mut literal = false;
    for (range, event) in events.drain(..) {
        match event {
            MarkdownEvent::Start(ref tag) => {
                literal |= matches!(
                    tag,
                    MarkdownTag::CodeBlock { .. } | MarkdownTag::MetadataBlock(_)
                );
                containers.push(Vec::new());
            }
            MarkdownEvent::End(ref tag) => {
                if matches!(
                    tag,
                    MarkdownTagEnd::CodeBlock | MarkdownTagEnd::MetadataBlock(_)
                ) {
                    literal = false;
                }
                containers.pop();
            }
            MarkdownEvent::Text if !literal => {
                let text = &source[range.clone()];
                let mut cursor = range.start;
                for (index, _) in text.match_indices("==") {
                    let start = range.start + index;
                    if source.as_bytes()[..start]
                        .iter()
                        .rev()
                        .take_while(|c| **c == b'\\')
                        .count()
                        % 2
                        != 0
                    {
                        continue;
                    }
                    if start > cursor {
                        output.push((cursor..start, MarkdownEvent::Text));
                    }
                    let marker = start..start + 2;
                    if let Some(stack) = containers.last_mut() {
                        if let Some(&(opening, false)) = stack.last() {
                            stack.pop();
                            output[opening].1 = MarkdownEvent::StartHighlight;
                            output.push((marker.clone(), MarkdownEvent::EndDecoration));
                        } else {
                            stack.push((output.len(), false));
                            output.push((marker.clone(), MarkdownEvent::Text));
                        }
                    }
                    cursor = marker.end;
                }
                if cursor < range.end {
                    output.push((cursor..range.end, MarkdownEvent::Text));
                }
                continue;
            }
            MarkdownEvent::InlineHtml if !literal => {
                if let Some(stack) = containers.last_mut() {
                    match &source[range.clone()] {
                        "<u>" => stack.push((output.len(), true)),
                        "</u>" => {
                            if let Some(&(opening, true)) = stack.last() {
                                stack.pop();
                                output[opening].1 = MarkdownEvent::StartUnderline;
                                output.push((range, MarkdownEvent::EndDecoration));
                                continue;
                            }
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
        output.push((range, event));
    }
    *events = output;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::parse_document;

    #[test]
    fn decorations_respect_source_boundaries_and_literal_code() {
        let text = "<u>正文 **bold**</u> ==重点==\n\n```\n==literal==\n```\n\n<u>open";
        let parsed = parse_document(text, true, true, true, true);
        assert_eq!(
            parsed
                .events
                .iter()
                .filter(|(_, ev)| *ev == MarkdownEvent::StartUnderline)
                .count(),
            1
        );
        assert_eq!(
            parsed
                .events
                .iter()
                .filter(|(_, ev)| *ev == MarkdownEvent::StartHighlight)
                .count(),
            1
        );
        assert_eq!(
            parsed
                .events
                .iter()
                .filter(|(_, ev)| *ev == MarkdownEvent::EndDecoration)
                .count(),
            2
        );
    }
}
