use crate::parser::{MarkdownEvent, MarkdownTag, MarkdownTagEnd};
use std::ops::Range;

/// CommonMark treats the second `**` in `**说明。**接下去` as an opener. Only recover
/// contiguous literal text at the start of a paragraph or item, so a delimiter
/// cannot cross a link, an escape, a code span or any already parsed formatting.
pub(crate) fn resolve_cjk_strong(events: &mut Vec<(Range<usize>, MarkdownEvent)>, source: &str) {
    let mut index = 0;
    while let Some((_, event)) = events.get(index) {
        index += 1;
        if !matches!(
            event,
            MarkdownEvent::Start(MarkdownTag::Paragraph | MarkdownTag::Item)
        ) {
            continue;
        }
        let Some((first, MarkdownEvent::Text)) = events.get(index) else {
            continue;
        };
        let start = first.start;
        if !source
            .get(start..)
            .is_some_and(|text| text.starts_with("**"))
            || source.get(..start).is_some_and(|text| text.ends_with('\\'))
        {
            continue;
        }

        let mut end_index = index;
        let mut end = start;
        while let Some((range, MarkdownEvent::Text)) = events.get(end_index)
            && range.start == end
        {
            end = range.end;
            end_index += 1;
        }
        let Some((sentence, suffix)) = source
            .get(start + 2..end)
            .and_then(|text| text.split_once("**"))
        else {
            continue;
        };
        if !sentence.starts_with(char::is_alphanumeric)
            || sentence.contains(['*', '\\'])
            || !sentence.ends_with(['。', '！', '？', '：', '；', '，'])
            || !suffix.starts_with(
                |character| matches!(character, '\u{3400}'..='\u{4dbf}' | '\u{4e00}'..='\u{9fff}'),
            )
        {
            continue;
        }

        let content = start + 2..start + 2 + sentence.len();
        let strong = start..content.end + 2;
        events.splice(
            index..end_index,
            [
                (strong.clone(), MarkdownEvent::Start(MarkdownTag::Strong)),
                (content, MarkdownEvent::Text),
                (strong.clone(), MarkdownEvent::End(MarkdownTagEnd::Strong)),
                (strong.end..end, MarkdownEvent::Text),
            ],
        );
    }
}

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
    fn test_agent_strong_preserves_literals_and_existing_markdown() {
        for source in [
            "**未闭合。",
            "**未闭合。*",
            "***三颗星。***继续",
            "** 有空格。**继续",
            "**英文.**继续",
            "**中文。**next",
            r"\**转义。**继续",
            r"**转义。\**继续",
            "`**代码。**继续`",
            "```\n**代码。**继续\n```",
            "**有`代码`。**继续",
            "[**链接。**继续](https://example.org)",
            "![**图片。**继续](sample.png)",
            "**有[链接](https://example.org)。**继续",
            "**原本就加粗。** 继续",
            "**分段。\n\n**继续",
        ] {
            let events = parse_document(source, false, false, true, false).events;
            let mut resolved = events.clone();
            resolve_cjk_strong(&mut resolved, source);
            assert_eq!(resolved, events, "{source}");
        }
    }

    #[test]
    fn test_agent_strong_handles_separate_paragraphs_and_list_items() {
        let source = "**说明：**中文\n\n- **可以吗？**当然\n- **真的！**没错";
        let mut events = parse_document(source, false, false, true, false).events;
        resolve_cjk_strong(&mut events, source);
        let spans = events
            .iter()
            .filter(|(_, event)| matches!(event, MarkdownEvent::Start(MarkdownTag::Strong)))
            .filter_map(|(range, _)| source.get(range.clone()))
            .collect::<Vec<_>>();
        assert_eq!(spans, ["**说明：**", "**可以吗？**", "**真的！**"]);
    }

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
