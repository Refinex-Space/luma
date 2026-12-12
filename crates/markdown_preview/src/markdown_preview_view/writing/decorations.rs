use super::*;
use editor::{FoldPlaceholder, HighlightKey, display_map::Crease};
use gpui::{FontStyle, FontWeight, HighlightStyle, StrikethroughStyle};
use markdown::parser::MarkdownTag;

#[derive(Clone, Copy, PartialEq)]
enum InlineStyle {
    Strong,
    Emphasis,
    Strike,
    Code,
    Underline,
    Highlight,
}

#[derive(Clone, PartialEq)]
struct Mark {
    style: InlineStyle,
    range: Range<usize>,
    opening: usize,
    closing: usize,
}

#[derive(Default)]
pub(super) struct Decorations {
    marks: Vec<Mark>,
    folded: Vec<Range<editor::Anchor>>,
    quote_prefixes: Vec<Range<editor::Anchor>>,
}

impl Decorations {
    pub(super) fn reset(
        &mut self,
        parsed: &ParsedMarkdown,
        block: Range<usize>,
        quote: bool,
        editor: &mut Editor,
        cx: &mut Context<Editor>,
    ) {
        let mut marks = Vec::new();
        let mut decorations = Vec::new();
        for (span, event) in parsed
            .events
            .iter()
            .filter(|(span, _)| span.start >= block.start && span.end <= block.end)
        {
            let mark = match event {
                MarkdownEvent::StartUnderline | MarkdownEvent::StartHighlight => {
                    let style = if matches!(event, MarkdownEvent::StartUnderline) {
                        InlineStyle::Underline
                    } else {
                        InlineStyle::Highlight
                    };
                    decorations.push((span.clone(), style));
                    continue;
                }
                MarkdownEvent::EndDecoration => {
                    if let Some((start, style)) = decorations.pop()
                        && start.end < span.start
                    {
                        marks.push(Mark {
                            range: start.start - block.start..span.end - block.start,
                            opening: start.len(),
                            closing: span.len(),
                            style,
                        });
                    }
                    continue;
                }
                MarkdownEvent::Start(MarkdownTag::Strong) => {
                    Some((span.clone(), 2, InlineStyle::Strong))
                }
                MarkdownEvent::Start(MarkdownTag::Emphasis) => {
                    Some((span.clone(), 1, InlineStyle::Emphasis))
                }
                MarkdownEvent::Start(MarkdownTag::Strikethrough) => {
                    let delimiters = parsed.source[span.clone()]
                        .bytes()
                        .take_while(|b| *b == b'~')
                        .count()
                        .min(2);
                    Some((span.clone(), delimiters, InlineStyle::Strike))
                }
                MarkdownEvent::Code | MarkdownEvent::SubstitutedCode(_) => {
                    let before = parsed.source[block.start..span.start]
                        .bytes()
                        .rev()
                        .take_while(|b| *b == b'`')
                        .count();
                    let after = parsed.source[span.end..block.end]
                        .bytes()
                        .take_while(|b| *b == b'`')
                        .count();
                    (before == after && before > 0).then(|| {
                        (
                            span.start - before..span.end + after,
                            before,
                            InlineStyle::Code,
                        )
                    })
                }
                _ => None,
            };
            if let Some((source, width, style)) = mark
                && width > 0
                && source.len() > width * 2
                && parsed
                    .source
                    .get(source.start..source.start + width)
                    .zip(parsed.source.get(source.end - width..source.end))
                    .is_some_and(|(opening, closing)| {
                        opening == closing
                            && opening
                                .bytes()
                                .all(|byte| matches!(byte, b'*' | b'_' | b'~' | b'`'))
                    })
            {
                let range = source.start - block.start..source.end - block.start;
                marks.push(Mark {
                    style,
                    range,
                    opening: width,
                    closing: width,
                });
            }
        }
        self.marks = marks;
        let snapshot = editor.buffer().read(cx).snapshot(cx);
        self.quote_prefixes.clear();
        if quote {
            let contents = &parsed.source[block];
            for (newline, _) in contents.match_indices('\n') {
                let start = newline + 1;
                let suffix = &contents[start..];
                let Some(body) = suffix.strip_prefix('>') else {
                    continue;
                };
                let end = start + if body.starts_with(' ') { 2 } else { 1 };
                self.quote_prefixes.push(
                    snapshot.anchor_after(MultiBufferOffset(start))
                        ..snapshot.anchor_before(MultiBufferOffset(end)),
                );
            }
        }
        for (style, key, highlight) in [
            (
                InlineStyle::Underline,
                HighlightKey::MarkdownUnderline,
                HighlightStyle {
                    underline: Some(gpui::UnderlineStyle {
                        thickness: px(1.),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            ),
            (
                InlineStyle::Highlight,
                HighlightKey::MarkdownHighlight,
                HighlightStyle {
                    background_color: Some(cx.theme().colors().search_match_background),
                    ..Default::default()
                },
            ),
            (
                InlineStyle::Strong,
                HighlightKey::MarkdownStrong,
                HighlightStyle {
                    font_weight: Some(FontWeight::BOLD),
                    ..Default::default()
                },
            ),
            (
                InlineStyle::Emphasis,
                HighlightKey::MarkdownEmphasis,
                HighlightStyle {
                    font_style: Some(FontStyle::Italic),
                    ..Default::default()
                },
            ),
            (
                InlineStyle::Strike,
                HighlightKey::MarkdownStrike,
                HighlightStyle {
                    strikethrough: Some(StrikethroughStyle {
                        thickness: px(1.),
                        color: None,
                    }),
                    ..Default::default()
                },
            ),
        ] {
            let ranges = self
                .marks
                .iter()
                .filter(|mark| mark.style == style)
                .map(|mark| {
                    snapshot.anchor_after(MultiBufferOffset(mark.range.start))
                        ..snapshot.anchor_before(MultiBufferOffset(mark.range.end))
                })
                .collect();
            editor.highlight_text(key, ranges, highlight, cx);
        }
    }

    pub(super) fn reveal_at_selection(
        &mut self,
        editor: &mut Editor,
        window: &mut Window,
        cx: &mut Context<Editor>,
    ) {
        let display = editor.display_snapshot(cx);
        let snapshot = display.buffer_snapshot();
        let selections = editor.selections.all::<MultiBufferOffset>(&display);
        let mut fold = self.quote_prefixes.clone();
        for mark in &self.marks {
            if mark.range.end > snapshot.len().0
                || selections.iter().any(|selection| {
                    selection.start.0 <= mark.range.end && mark.range.start <= selection.end.0
                })
            {
                continue;
            }
            for range in [
                mark.range.start..mark.range.start + mark.opening,
                mark.range.end - mark.closing..mark.range.end,
            ] {
                fold.push(
                    snapshot.anchor_after(MultiBufferOffset(range.start))
                        ..snapshot.anchor_before(MultiBufferOffset(range.end)),
                );
            }
        }
        if fold == self.folded {
            return;
        }
        if !self.folded.is_empty() {
            editor.unfold_ranges(&self.folded, false, false, cx);
        }
        let placeholder = FoldPlaceholder {
            collapsed_text: Some("\u{200b}".into()),
            merge_adjacent: false,
            ..Default::default()
        };
        editor.fold_creases(
            fold.iter()
                .map(|range| Crease::simple(range.clone(), placeholder.clone()))
                .collect(),
            false,
            window,
            cx,
        );
        self.folded = fold;
    }

    pub(super) fn clear(&mut self, editor: &mut Editor, cx: &mut Context<Editor>) {
        if !self.folded.is_empty() {
            editor.unfold_ranges(&self.folded, false, false, cx);
        }
        for key in [
            HighlightKey::MarkdownUnderline,
            HighlightKey::MarkdownHighlight,
            HighlightKey::MarkdownStrong,
            HighlightKey::MarkdownEmphasis,
            HighlightKey::MarkdownStrike,
        ] {
            editor.clear_highlights(key, cx);
        }
        *self = Default::default();
    }
}
