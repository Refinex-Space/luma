use crate::parser::{MarkdownEvent, MarkdownTag, MarkdownTagEnd};
use std::{collections::BTreeMap, ops::Range};
use unicode_width::UnicodeWidthChar;

/// GPUI grids support repeated tracks. Give each column a bounded number of
/// those tracks so long descriptions get space without squeezing short labels.
pub(super) fn column_spans(
    source: &str,
    events: &[(Range<usize>, MarkdownEvent)],
) -> BTreeMap<usize, Vec<u16>> {
    let mut tables = BTreeMap::new();
    let mut widths = Vec::new();
    let mut table_start = 0;
    let mut column = 0;
    let mut in_cell = false;
    let mut width: u16 = 0;
    for (span, event) in events {
        match event {
            MarkdownEvent::Start(MarkdownTag::Table(alignments)) => {
                table_start = span.start;
                widths = vec![3; alignments.len()];
            }
            MarkdownEvent::Start(MarkdownTag::TableHead | MarkdownTag::TableRow) => column = 0,
            MarkdownEvent::Start(MarkdownTag::TableCell) => {
                in_cell = true;
                width = 0;
            }
            MarkdownEvent::End(MarkdownTagEnd::TableCell) => {
                if let Some(track) = widths.get_mut(column) {
                    *track = (*track).max(width.div_ceil(3).clamp(3, 12));
                }
                column += 1;
                in_cell = false;
            }
            MarkdownEvent::End(MarkdownTagEnd::Table) => {
                // Extremely wide tables retain a horizontally scrollable grid.
                if (1..=16).contains(&widths.len()) {
                    tables.insert(table_start, std::mem::take(&mut widths));
                }
            }
            _ if in_cell && width < 36 => {
                let text = match event {
                    MarkdownEvent::Text | MarkdownEvent::Code => &source[span.clone()],
                    MarkdownEvent::SubstitutedText(text) | MarkdownEvent::SubstitutedCode(text) => {
                        text
                    }
                    _ => continue,
                };
                for ch in text.chars() {
                    width += ch.width().unwrap_or(0) as u16;
                    if width >= 36 {
                        break;
                    }
                }
            }
            _ => {}
        }
    }
    tables
}

pub(super) fn is_image_paragraph(
    source: &str,
    paragraph: &Range<usize>,
    children: &[(Range<usize>, MarkdownEvent)],
) -> bool {
    let Some((span, first)) = children.first() else {
        return false;
    };
    let is_image = matches!(first, MarkdownEvent::Start(MarkdownTag::Image { .. }))
        || matches!(first, MarkdownEvent::Start(MarkdownTag::Link { .. }))
            && matches!(
                children.get(1),
                Some((_, MarkdownEvent::Start(MarkdownTag::Image { .. })))
            )
            && children
                .iter()
                .skip_while(|(_, event)| {
                    !matches!(event, MarkdownEvent::End(MarkdownTagEnd::Image))
                })
                .nth(1)
                .is_some_and(|(_, event)| {
                    matches!(event, MarkdownEvent::End(MarkdownTagEnd::Link))
                });
    is_image
        && paragraph.start <= span.start
        && span.end <= paragraph.end
        && source[paragraph.start..span.start].trim().is_empty()
        && source[span.end..paragraph.end].trim().is_empty()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::parse_document;

    #[test]
    fn center_only_standalone_media() {
        for (input, centered) in [
            ("![图](chart.svg)", true),
            ("[![图](chart.svg)](guide.md)", true),
            ("[![图](chart.svg) 说明](guide.md)", false),
            ("说明 ![图](chart.svg)", false),
        ] {
            let parsed = parse_document(input, true, true, true, true);
            let (index, (paragraph, _)) = parsed
                .events
                .iter()
                .enumerate()
                .find(|(_, (_, event))| {
                    matches!(event, MarkdownEvent::Start(MarkdownTag::Paragraph))
                })
                .expect("paragraph");
            assert_eq!(
                is_image_paragraph(input, paragraph, &parsed.events[index + 1..]),
                centered,
                "{input}"
            );
        }
    }
}
