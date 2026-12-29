mod cells;
mod decorations;
mod task_items;

use super::*;
use editor::{EditorMode, ExcerptRange, MultiBuffer, PathKey};
use language::{TextBufferSnapshot, ToOffset as _};
use markdown::ParsedMarkdown;
use markdown::parser::{CodeBlockKind, MarkdownEvent, MarkdownTag};

gpui::actions!(
    markdown,
    [
        /// Switches the current Markdown document between reading and writing.
        ToggleWritingMode
    ]
);

pub(super) struct WritingState {
    pub(super) enabled: bool,
    pub(super) owns_edits: bool,
    pub(super) needs_initial_block: bool,
    pub(super) editor: Option<Entity<Editor>>,
    pub(super) source: Option<Entity<Editor>>,
    pub(super) language_picker: Option<language_picker::LanguagePicker>,
    pub(super) pending_selection: Option<WindowSelection>,
    cell: bool,
    content: Content,
    range: Option<Range<language::Anchor>>,
    snapshots: Vec<(SharedString, TextBufferSnapshot)>,
    decorations: decorations::Decorations,
    subscription: Option<Subscription>,
}

#[derive(Clone, PartialEq)]
pub(super) struct WindowSelection {
    excerpt: Range<language::Anchor>,
    selection: Range<language::Anchor>,
    content: Content,
}

impl WritingState {
    pub(super) fn new(enabled: bool) -> Self {
        Self {
            enabled,
            owns_edits: false,
            needs_initial_block: enabled,
            editor: None,
            source: None,
            language_picker: None,
            pending_selection: None,
            cell: false,
            content: Content::Block,
            range: None,
            snapshots: Vec::new(),
            decorations: Default::default(),
            subscription: None,
        }
    }

    pub(super) fn active_editor(&self) -> Option<&Entity<Editor>> {
        self.range.as_ref()?;
        self.editor.as_ref().filter(|_| self.enabled)
    }

    pub(super) fn window_selection(&self, cx: &App) -> Result<Option<WindowSelection>> {
        let Some(writer) = self.active_editor() else {
            return Ok(self.pending_selection.clone());
        };
        let editor = writer.read(cx);
        anyhow::ensure!(
            editor.selections.count() == 1
                && editor.selections.pending_anchor().is_none()
                && editor
                    .text_highlights(editor::HighlightKey::InputComposition, cx)
                    .is_none(),
            "unfinished Markdown selection"
        );
        // Only document anchors survive replacing a window's excerpt editor.
        let selection = editor.selections.newest_anchor();
        let snapshot = editor.buffer().read(cx).snapshot(cx);
        let (tail, _) = snapshot
            .anchor_to_buffer_anchor(selection.tail())
            .context("missing selection tail")?;
        let (head, _) = snapshot
            .anchor_to_buffer_anchor(selection.head())
            .context("missing selection head")?;
        Ok(Some(WindowSelection {
            excerpt: self.range.clone().context("missing writing block")?,
            selection: tail..head,
            content: self.content,
        }))
    }

    pub(super) fn mode(&self) -> MarkdownOpenMode {
        if self.source.is_some() {
            MarkdownOpenMode::Source
        } else if self.enabled {
            MarkdownOpenMode::Write
        } else {
            MarkdownOpenMode::Preview
        }
    }

    pub(super) fn mode_name(&self) -> &'static str {
        match self.mode() {
            MarkdownOpenMode::Source => ui::t("Source code"),
            MarkdownOpenMode::Write => ui::t("Writing"),
            MarkdownOpenMode::Preview => ui::t("Preview"),
        }
    }

    pub(super) fn reset_document(&mut self) {
        *self = Self::new(self.enabled);
    }

    pub(super) fn remember_snapshot(
        &mut self,
        parsed: &ParsedMarkdown,
        source: SharedString,
        snapshot: TextBufferSnapshot,
    ) {
        // A click may arrive after a collaborator edited the buffer but before the
        // corresponding parse finished. Resolve its position in the snapshot that was drawn.
        self.snapshots
            .retain(|(text, _)| text == parsed.source() && text != &source);
        self.snapshots.push((source, snapshot));
    }

    pub(super) fn snapshot(&self, parsed: &ParsedMarkdown) -> Option<&TextBufferSnapshot> {
        self.snapshots
            .iter()
            .rev()
            .find(|(text, _)| {
                std::ptr::eq::<str>(text.as_ref(), parsed.source().as_ref())
                    || text == parsed.source()
            })
            .map(|(_, snapshot)| snapshot)
    }
}

fn block_range(parsed: &ParsedMarkdown, offset: usize) -> Range<usize> {
    let (mut start, mut end) = (0, parsed.source.len());
    for (range, event) in parsed.events.iter() {
        if !matches!(event, MarkdownEvent::RootStart) {
            continue;
        }
        if range.start <= offset
            && (offset < range.end || offset == parsed.source.len() && offset == range.end)
        {
            start = range.start;
            end = range.end;
            break;
        }
        if range.start > offset {
            end = range.start;
            break;
        }
        start = range.end;
    }
    let source = &parsed.source[start..end];
    if let Some(trimmed) = source.strip_suffix('\n') {
        end = start + trimmed.len();
    }
    start..end
}

#[derive(Clone, Copy, PartialEq)]
enum Content {
    Block,
    Task,
    Quote,
    Code,
    Formula,
}

fn editable_content(
    parsed: &ParsedMarkdown,
    root: Range<usize>,
    offset: usize,
    markdown: &Markdown,
) -> Option<(Range<usize>, Content)> {
    let source = parsed.source.as_ref();
    let mut quoted = false;
    let mut paragraph = None;
    for (span, event) in parsed
        .events
        .iter()
        .skip_while(|(span, _)| span.start < root.start)
        .take_while(|(span, _)| span.start <= root.end)
    {
        match event {
            MarkdownEvent::Start(MarkdownTag::CodeBlock { kind, metadata })
                if span.contains(&offset) || span.start == root.start =>
            {
                if !markdown.code_body_visible(span.start) {
                    return None;
                }
                let mut body = metadata.content_range.clone();
                if !matches!(kind, CodeBlockKind::Indented)
                    && !source.get(span.start..body.start)?.contains('\n')
                {
                    return None;
                }
                if source.get(body.clone())?.ends_with('\n') {
                    body.end -= 1;
                }
                return Some((body, Content::Code));
            }
            MarkdownEvent::Start(MarkdownTag::BlockQuote(_)) => quoted = true,
            MarkdownEvent::Start(MarkdownTag::Paragraph) if quoted => {
                if paragraph.is_none() || span.contains(&offset) || span.end <= offset {
                    let mut body = span.clone();
                    if source.get(body.clone())?.ends_with('\n') {
                        body.end -= 1;
                    }
                    paragraph = Some(body);
                }
            }
            MarkdownEvent::Math { display: true, .. }
            | MarkdownEvent::Start(MarkdownTag::Image { .. })
                if root.start == span.start && root.end == span.end =>
            {
                return None;
            }
            MarkdownEvent::Start(MarkdownTag::MetadataBlock(_) | MarkdownTag::HtmlBlock)
                if span.start == root.start =>
            {
                return None;
            }
            _ => {}
        }
    }
    if quoted {
        paragraph.map(|span| (span, Content::Quote))
    } else {
        Some((root, Content::Block))
    }
}

fn quote_lines(
    _: &editor::MultiBufferSnapshot,
    edits: &mut Vec<(Range<MultiBufferOffset>, Arc<str>)>,
) {
    for (_, text) in edits {
        if text.contains('\n') {
            *text = text.replace("\n", "\n> ").into();
        }
    }
}

fn code_body(
    snapshot: &editor::MultiBufferSnapshot,
    edits: &mut Vec<(Range<MultiBufferOffset>, Arc<str>)>,
) {
    // An empty fence may have no blank line between its opening and closing
    // delimiters. Keep the closing fence on a separate line on first input.
    if snapshot
        .point_to_buffer_offset(snapshot.len())
        .is_some_and(|(source, end)| matches!(source.chars_at(end.0).next(), Some('`' | '~')))
        && let Some((_, text)) = edits
            .iter_mut()
            .find(|(range, _)| range.end == snapshot.len())
        && !text.ends_with('\n')
    {
        *text = format!("{text}\n").into();
    }
}

fn formula_body(raw: &str, start: usize) -> Option<Range<usize>> {
    let (offset, text) = if let Some(dollars) = raw.strip_prefix("$$") {
        let text = dollars.strip_suffix("$$")?;
        let offset = 2 + usize::from(text.starts_with('\n'));
        (offset, text.strip_prefix('\n').unwrap_or(text))
    } else {
        let (fence, body) = raw.split_once('\n')?;
        let (text, _) = body.trim_end_matches('\n').rsplit_once('\n')?;
        return Some(start + fence.len() + 1..start + fence.len() + 1 + text.len());
    };
    let body_start = start + offset;
    Some(body_start..body_start + text.strip_suffix('\n').unwrap_or(text).len())
}

impl MarkdownPreviewView {
    pub(super) fn edit_block(
        &mut self,
        offset: usize,
        parsed: &ParsedMarkdown,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.edit_content(offset, None, parsed, window, cx);
    }

    pub(super) fn edit_formula(
        &mut self,
        span: Range<usize>,
        display: bool,
        parsed: &ParsedMarkdown,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let root = block_range(parsed, span.start);
        if !display || root.start != span.start || span.end < root.end {
            self.edit_block(span.start + if display { 2 } else { 1 }, parsed, window, cx);
            return;
        }
        let Some(raw) = parsed.source.get(span.clone()) else {
            return;
        };
        let Some(body) = formula_body(raw, span.start) else {
            return;
        };
        let caret = body.start;
        self.edit_content(caret, Some((body, Content::Formula)), parsed, window, cx);
        self.markdown.update(cx, |markdown, cx| {
            markdown.request_autoscroll_to_source_index(caret, cx);
        });
    }

    fn finish_formula(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.writing.range = None;
        self.update_markdown_from_active_editor(false, false, window, cx);
        window.focus(&self.focus_handle, cx);
        cx.notify();
    }

    fn edit_content(
        &mut self,
        offset: usize,
        explicit: Option<(Range<usize>, Content)>,
        parsed: &ParsedMarkdown,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(source_editor) = self.active_editor.as_ref().map(|s| s.editor.clone()) else {
            return;
        };
        if !self.writing.enabled || source_editor.read(cx).read_only(cx) {
            return;
        }
        let Some(buffer) = source_editor.read(cx).buffer().read(cx).as_singleton() else {
            return;
        };
        let Some(snapshot) = self.writing.snapshot(parsed) else {
            return;
        };
        if snapshot.remote_id() != buffer.read(cx).remote_id()
            || offset > parsed.source.len()
            || !parsed.source.is_char_boundary(offset)
        {
            return;
        }
        let root = block_range(parsed, offset);
        let table = parsed.events.iter().find_map(|(span, event)| {
            (matches!(
                event,
                MarkdownEvent::Start(markdown::parser::MarkdownTag::Table(_))
            ) && span.start <= offset
                && offset < span.end)
                .then(|| span.clone())
        });
        let cell = table.and_then(|table| {
            cells::cells(parsed, table).min_by_key(|cell| {
                cell.start.saturating_sub(offset) + offset.saturating_sub(cell.end)
            })
        });
        let is_cell = cell.is_some();
        let target = if let Some(target) = explicit {
            Some(target)
        } else if let Some(cell) = cell {
            Some((cell, Content::Block))
        } else if let Some(body) = parsed.task_body_for_source_index(offset) {
            Some((body, Content::Task))
        } else {
            editable_content(parsed, root, offset, self.markdown.read(cx))
        };
        let Some((range, content)) = target else {
            self.writing.needs_initial_block = false;
            if self.writing.range.take().is_some() {
                window.focus(&self.focus_handle, cx);
                cx.notify();
            }
            return;
        };
        let cursor = snapshot.anchor_after(offset.clamp(range.start, range.end));
        let anchors = snapshot.anchor_before(range.start)..snapshot.anchor_after(range.end);
        self.writing.cell = is_cell;
        self.writing.content = content;
        let current = buffer.read(cx).snapshot();
        let points = current.offset_to_point(anchors.start.to_offset(&current))
            ..current.offset_to_point(anchors.end.to_offset(&current));
        source_editor.update(cx, |editor, cx| editor.finalize_last_transaction(cx));
        let project = source_editor.read(cx).project().cloned();
        let editor = self
            .writing
            .editor
            .get_or_insert_with(|| {
                let multi = cx.new(|cx| MultiBuffer::for_document_excerpts(buffer.clone(), cx));
                cx.new(|cx| {
                    let mut editor = Editor::new(
                        EditorMode::AutoHeight {
                            min_lines: 1,
                            max_lines: None,
                        },
                        multi,
                        project,
                        window,
                        cx,
                    );
                    editor.set_show_gutter(false, cx);
                    editor.set_show_indent_guides(false, cx);
                    editor.set_show_wrap_guides(false, cx);
                    editor.set_show_vertical_scrollbar(false, cx);
                    editor.set_soft_wrap();
                    editor
                })
            })
            .clone();
        editor.update(cx, |editor, cx| self.writing.decorations.clear(editor, cx));
        if self.writing.subscription.is_none() {
            self.writing.subscription = Some(cx.subscribe_in(
                &editor,
                window,
                |this, editor, event, window, cx| {
                    let moved = matches!(event, EditorEvent::SelectionsChanged { .. });
                    if !moved
                        && !matches!(
                            event,
                            EditorEvent::BufferEdited { .. }
                                | EditorEvent::BuffersEdited { .. }
                                | EditorEvent::Edited { .. }
                        )
                    {
                        return;
                    }
                    let parsed = this.markdown.read(cx).parsed_markdown_snapshot();
                    let current = this
                        .active_editor
                        .as_ref()
                        .and_then(|state| state.editor.read(cx).buffer().read(cx).as_singleton());
                    let matches_parse = current.is_some_and(|buffer| {
                        this.writing.snapshot(&parsed).is_some_and(|snapshot| {
                            buffer.read(cx).version() == *snapshot.version()
                        })
                    });
                    editor.update(cx, |editor, cx| {
                        if this.writing.content == Content::Code && this.writing.range.is_some() {
                            let display = editor.display_snapshot(cx);
                            let snapshot = display.buffer_snapshot();
                            let end = snapshot.len();
                            // A newly inserted fence separator belongs to the document,
                            // not to the next typed character or IME composition.
                            if end.0 > 0
                                && editor.selections.count() == 1
                                && editor
                                    .selections
                                    .newest::<MultiBufferOffset>(&display)
                                    .range()
                                    == (end..end)
                                && snapshot.point_to_buffer_offset(end).is_some_and(
                                    |(source, offset)| {
                                        matches!(source.chars_at(offset.0).next(), Some('`' | '~'))
                                            && source.reversed_chars_at(offset.0).next()
                                                == Some('\n')
                                    },
                                )
                            {
                                let caret = end - 1;
                                editor.change_selections(
                                    Default::default(),
                                    window,
                                    cx,
                                    |selections| selections.select_ranges([caret..caret]),
                                );
                            }
                        }
                        if !matches_parse {
                            this.writing.decorations.clear(editor, cx);
                        } else if moved {
                            this.writing
                                .decorations
                                .reveal_at_selection(editor, window, cx);
                        }
                    });
                },
            ));
        }
        editor.read(cx).buffer().clone().update(cx, |multi, cx| {
            multi.set_excerpt_edit_filter(match content {
                Content::Quote => Some(quote_lines),
                Content::Code => Some(code_body),
                _ if is_cell => Some(cells::constrain_edits),
                _ => None,
            });
            multi.set_excerpt_ranges_for_path(
                PathKey::sorted(0),
                buffer,
                &current,
                vec![ExcerptRange::new(points)],
                cx,
            );
        });
        let relative_offset = cursor
            .to_offset(&current)
            .saturating_sub(anchors.start.to_offset(&current));
        let style = MarkdownStyle::themed_with_overrides(
            MarkdownFont::Preview,
            &self.resolve_preview_theme(cx),
            window,
            cx,
        );
        let mut refinement = gpui::TextStyleRefinement {
            font_family: Some(style.base_text_style.font_family.clone()),
            font_size: Some(style.base_text_style.font_size),
            line_height: Some(style.paragraph_line_height),
            ..Default::default()
        };
        if let Some(heading) = parsed
            .headings
            .iter()
            .find(|heading| range.contains(&heading.source_offset))
            && let Some(levels) = style.heading_level_styles
        {
            let heading_style = match heading.level {
                1 => levels.h1,
                2 => levels.h2,
                3 => levels.h3,
                4 => levels.h4,
                5 => levels.h5,
                _ => levels.h6,
            };
            if let Some(heading_style) = heading_style {
                refinement.font_weight = heading_style.font_weight;
                refinement.font_size = heading_style.font_size;
            }
        }
        if is_cell && let Some(cell_style) = parsed.table_cell_style(range.start) {
            refinement.text_align = cell_style.text_align;
            refinement.font_weight = cell_style.font_weight;
        }
        let allows_formatting = matches!(content, Content::Block | Content::Quote | Content::Task);
        if !allows_formatting {
            refinement = style.code_block.text.clone();
        } else if content == Content::Quote {
            refinement.color = style.block_quote.color;
        }
        let host = cx.weak_entity();
        editor.update(cx, |editor, _| {
            editor.set_markdown_table_source(
                self.writing.cell.then(|| source_editor.downgrade()),
                move |ranges, window, cx| {
                    if let Some(host) = host.upgrade() {
                        host.update(cx, |view, cx| {
                            view.reveal_source_selection(ranges, window, cx)
                        });
                    }
                },
            );
            editor.set_markdown_writing_surface(allows_formatting);
            editor.set_text_style_refinement(refinement);
        });
        Self::change_selection_to_source_index(&editor, relative_offset, true, window, cx);
        self.writing.needs_initial_block = false;
        self.writing.range = Some(anchors);
        self.writing.owns_edits = true;
        self.refresh_writing_decorations(window, cx);
        cx.notify();
    }

    pub(super) fn release_hidden_code_editor(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.writing.content != Content::Code {
            return;
        }
        let Some(range) = self.writing.range.as_ref() else {
            return;
        };
        let markdown = self.markdown.read(cx);
        let parsed = markdown.parsed_markdown_snapshot();
        let Some(snapshot) = self.writing.snapshot(&parsed) else {
            return;
        };
        if !snapshot.can_resolve(&range.start) {
            return;
        }
        let offset = range.start.to_offset(snapshot);
        let visible = parsed.events.iter().any(|(span, event)| {
            matches!(event, MarkdownEvent::Start(MarkdownTag::CodeBlock { .. }))
                && span.start <= offset
                && offset <= span.end
                && markdown.code_body_visible(span.start)
        });
        if !visible {
            self.writing.range = None;
            if self
                .writing
                .editor
                .as_ref()
                .is_some_and(|editor| editor.focus_handle(cx).contains_focused(window, cx))
            {
                window.focus(&self.focus_handle, cx);
            }
            cx.notify();
        }
    }

    pub(super) fn refresh_writing_decorations(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((editor, anchors)) = self
            .writing
            .editor
            .as_ref()
            .zip(self.writing.range.as_ref())
        else {
            return;
        };
        let parsed = self.markdown.read(cx).parsed_markdown_snapshot();
        let Some(snapshot) = self.writing.snapshot(&parsed) else {
            return;
        };
        let Some(current) = self
            .active_editor
            .as_ref()
            .and_then(|state| state.editor.read(cx).buffer().read(cx).as_singleton())
        else {
            return;
        };
        if current.read(cx).version() != *snapshot.version()
            || !snapshot.can_resolve(&anchors.start)
            || !snapshot.can_resolve(&anchors.end)
        {
            return;
        }
        let block = anchors.start.to_offset(snapshot)..anchors.end.to_offset(snapshot);
        if !self.writing.cell && matches!(self.writing.content, Content::Task | Content::Block) {
            let caret = editor.update(cx, |editor, cx| {
                let display = editor.display_snapshot(cx);
                block.start
                    + editor
                        .selections
                        .newest::<MultiBufferOffset>(&display)
                        .head()
                        .0
            });
            if let Some(body) = parsed.task_body_for_source_index(caret) {
                if self.writing.content != Content::Task
                    || block.start != body.start
                    || block.end < body.end
                    || parsed
                        .source
                        .get(body.end..block.end)
                        .is_some_and(|tail| !tail.trim().is_empty())
                {
                    self.edit_content(caret, Some((body, Content::Task)), &parsed, window, cx);
                    return;
                }
            } else if self.writing.content == Content::Task {
                self.writing.range = None;
                if editor.focus_handle(cx).contains_focused(window, cx) {
                    window.focus(&self.focus_handle, cx);
                }
                cx.notify();
                return;
            }
        }
        if self.writing.content == Content::Block
            && !self.writing.cell
            && let Some(text) = parsed.source.get(block.clone())
            && text.trim().starts_with("$$")
            && text.trim().ends_with("$$")
            && let Some(formula) = parsed.events.iter().find_map(|(span, event)| {
                (matches!(event, MarkdownEvent::Math { display: true, .. })
                    && span.start >= block.start
                    && span.end <= block.end
                    && parsed.source.get(block.clone())?.trim()
                        == parsed.source.get(span.clone())?)
                .then_some(span.clone())
            })
            && let Some(body) = formula_body(&parsed.source[formula.clone()], formula.start)
        {
            // A Slash insertion starts in an ordinary paragraph. Keep its caret inside
            // the new formula when the document parser recognizes the completed block.
            let caret = editor.update(cx, |editor, cx| {
                let display = editor.display_snapshot(cx);
                block.start
                    + editor
                        .selections
                        .newest::<MultiBufferOffset>(&display)
                        .head()
                        .0
            });
            self.edit_content(caret, Some((body, Content::Formula)), &parsed, window, cx);
            return;
        }
        if self.writing.cell
            && !parsed.events.iter().any(|(cell, event)| {
                matches!(
                    event,
                    MarkdownEvent::Start(markdown::parser::MarkdownTag::TableCell)
                ) && cell.start <= block.start
                    && block.end <= cell.end
            })
        {
            self.writing.range = None;
            if editor.focus_handle(cx).contains_focused(window, cx) {
                window.focus(&self.focus_handle, cx);
            }
            cx.notify();
            return;
        }
        let editor = editor.clone();
        editor.update(cx, |editor, cx| {
            self.writing.decorations.reset(
                &parsed,
                block,
                self.writing.content == Content::Quote,
                editor,
                cx,
            );
            self.writing
                .decorations
                .reveal_at_selection(editor, window, cx);
        });
    }

    pub(super) fn render_writing_block(
        &self,
        element: MarkdownElement,
        cx: &Context<Self>,
    ) -> MarkdownElement {
        let Some((editor, anchors)) = self
            .writing
            .editor
            .as_ref()
            .zip(self.writing.range.as_ref())
        else {
            return element;
        };
        if !self.writing.enabled
            || self
                .active_editor
                .as_ref()
                .is_none_or(|state| state.editor.read(cx).read_only(cx))
        {
            return element;
        }
        let parsed = self.markdown.read(cx).parsed_markdown_snapshot();
        let Some(snapshot) = self.writing.snapshot(&parsed) else {
            return element;
        };
        if !snapshot.can_resolve(&anchors.start) || !snapshot.can_resolve(&anchors.end) {
            return element;
        }
        let range = anchors.start.to_offset(snapshot)..anchors.end.to_offset(snapshot);
        let cell = self.writing.cell;
        let field = div()
            .id("markdown-active-block")
            .on_drop({
                let editor = editor.clone();
                move |paths: &gpui::ExternalPaths, window, cx| {
                    if editor.update(cx, |editor, cx| {
                        editor.insert_dropped_markdown_images(paths.paths(), window, cx)
                    }) {
                        cx.stop_propagation();
                    } else {
                        cx.propagate();
                    }
                }
            })
            .w_full()
            .when(!cell && self.writing.content == Content::Block, |field| {
                field.py_1()
            })
            .when(cell, |field| field.min_w(px(56.)))
            .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_mouse_up(gpui::MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_action(
                cx.listener(|view, _: &zed_actions::editor::MoveUp, window, cx| {
                    view.adjacent_block(false, false, window, cx)
                }),
            )
            .on_action(
                cx.listener(|view, _: &zed_actions::editor::MoveDown, window, cx| {
                    view.adjacent_block(true, false, window, cx)
                }),
            )
            .capture_action(
                cx.listener(|view, _: &editor::actions::MoveLeft, window, cx| {
                    view.adjacent_block(false, true, window, cx)
                }),
            )
            .capture_action(
                cx.listener(|view, _: &editor::actions::MoveRight, window, cx| {
                    view.adjacent_block(true, true, window, cx)
                }),
            )
            .when(cell, |field| {
                field
                    .capture_action(cx.listener(|view, _: &editor::actions::Tab, window, cx| {
                        view.next_cell(true, window, cx)
                    }))
                    .capture_action(cx.listener(
                        |view, _: &editor::actions::Backtab, window, cx| {
                            view.next_cell(false, window, cx)
                        },
                    ))
            })
            .child(editor.clone());
        match self.writing.content {
            Content::Formula => {
                let colors = cx.theme().colors();
                let preview = parsed.equation_preview(&range, colors.text);
                let card = v_flex()
                    .id("markdown-formula-card")
                    .mb_3()
                    .rounded_md()
                    .border_1()
                    .border_color(colors.border_variant)
                    .capture_action(
                        cx.listener(|view, _: &editor::actions::Cancel, window, cx| {
                            view.finish_formula(window, cx);
                            cx.stop_propagation();
                        }),
                    )
                    .capture_key_down(cx.listener(
                        |view, event: &gpui::KeyDownEvent, window, cx| {
                            if event.keystroke.key == "escape" {
                                view.finish_formula(window, cx);
                                cx.stop_propagation();
                            }
                        },
                    ))
                    .on_mouse_down_out(cx.listener(
                        |view, event: &gpui::MouseDownEvent, window, cx| {
                            if event.button == gpui::MouseButton::Left
                                && view.writing.content == Content::Formula
                            {
                                view.finish_formula(window, cx);
                            }
                        },
                    ))
                    .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .child(div().p_2().bg(colors.element_background).child(field))
                    .child(
                        h_flex()
                            .debug_selector(|| "markdown-formula-result".into())
                            .min_h(px(42.))
                            .p_3()
                            .justify_center()
                            .border_t_1()
                            .border_color(colors.border_variant)
                            .children(preview),
                    );
                element.editing_block(range, card)
            }
            Content::Code => element.editing_code_body(range, field),
            Content::Quote => element.editing_paragraph(range, field),
            Content::Task => element.editing_task(
                range,
                field
                    .debug_selector(|| "markdown-task-editor".into())
                    .capture_action(cx.listener(Self::split_task)),
            ),
            Content::Block if cell => element.editing_table_cell(range, field),
            Content::Block => element.editing_block(range, field),
        }
    }

    pub(super) fn next_cell(&mut self, forward: bool, window: &mut Window, cx: &mut Context<Self>) {
        let parsed = self.markdown.read(cx).parsed_markdown_snapshot();
        let Some(snapshot) = self.writing.snapshot(&parsed) else {
            return;
        };
        let Some(anchor) = self.writing.range.as_ref().map(|range| range.start) else {
            return;
        };
        if !snapshot.can_resolve(&anchor) {
            return;
        }
        let start = anchor.to_offset(snapshot);
        let root = block_range(&parsed, start);
        let cells: Vec<_> = cells::cells(&parsed, root.start..root.end.saturating_add(1)).collect();
        if let Some((index, _)) = cells.iter().enumerate().min_by_key(|(_, cell)| {
            cell.start.saturating_sub(start) + start.saturating_sub(cell.end)
        }) {
            let next = if forward {
                index.checked_add(1)
            } else {
                index.checked_sub(1)
            };
            if let Some(next) = next.and_then(|i| cells.get(i)) {
                self.edit_block(next.start, &parsed, window, cx);
            }
        }
        cx.stop_propagation();
    }

    fn adjacent_block(
        &mut self,
        forward: bool,
        horizontal: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((editor, anchors)) = self
            .writing
            .editor
            .as_ref()
            .zip(self.writing.range.as_ref())
        else {
            cx.propagate();
            return;
        };
        if horizontal {
            let boundary = editor.update(cx, |editor, cx| {
                let display = editor.display_snapshot(cx);
                let selection = editor.selections.newest::<MultiBufferOffset>(&display);
                selection.is_empty()
                    && selection.start
                        == if forward {
                            display.buffer_snapshot().len()
                        } else {
                            MultiBufferOffset(0)
                        }
            });
            if !boundary {
                cx.propagate();
                return;
            }
        }
        let parsed = self.markdown.read(cx).parsed_markdown_snapshot();
        let Some(snapshot) = self.writing.snapshot(&parsed) else {
            cx.propagate();
            return;
        };
        if !snapshot.can_resolve(&anchors.start) || !snapshot.can_resolve(&anchors.end) {
            cx.propagate();
            return;
        }
        let (start, end) = (
            anchors.start.to_offset(snapshot),
            anchors.end.to_offset(snapshot),
        );
        let root = block_range(&parsed, start);
        let mut candidates = parsed.root_block_starts.iter().copied();
        let markdown = self.markdown.read(cx);
        let can_edit = |position: &usize| {
            let range = block_range(&parsed, *position);
            editable_content(&parsed, range, *position, markdown).is_some()
        };
        let target = if self.writing.content == Content::Task
            && let Some(next) = task_items::adjacent_task(&parsed, root.clone(), start, forward)
        {
            Some(next)
        } else if forward {
            candidates.find(|offset| *offset >= end && *offset > root.start && can_edit(offset))
        } else {
            candidates
                .rev()
                .find(|offset| *offset < root.start && can_edit(offset))
                .map(|offset| block_range(&parsed, offset).end)
        };
        if let Some(offset) = target {
            self.edit_block(offset, &parsed, window, cx);
            self.markdown.update(cx, |markdown, cx| {
                markdown.request_autoscroll_to_source_index(offset, cx)
            });
            cx.stop_propagation();
        } else {
            cx.propagate();
        }
    }

    pub(super) fn apply_document_mode(
        &mut self,
        mode: MarkdownOpenMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(owner) = self
            .active_editor
            .as_ref()
            .map(|state| state.editor.clone())
        else {
            return;
        };
        if self.mode != MarkdownPreviewMode::Default {
            return;
        }
        self.writing.range = None;
        self.writing.pending_selection = None;
        self.writing.enabled = mode == MarkdownOpenMode::Write && !owner.read(cx).read_only(cx);
        self.writing.needs_initial_block = self.writing.enabled;
        self.writing.source = (mode == MarkdownOpenMode::Source).then(|| {
            let source = owner.update(cx, |owner, cx| cx.new(|cx| owner.clone(window, cx)));
            super::outline::install_source_outline(&source, window, cx);
            source
        });
        self.writing.owns_edits |= self.writing.source.is_some();
        cx.emit(MarkdownPreviewEvent::DocumentModeChanged);
        cx.notify();
    }

    pub(super) fn open_initial_block(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let parsed = self.markdown.read(cx).parsed_markdown_snapshot();
        // An editor offset must never be interpreted against a previous parse (it may
        // even bisect a UTF-8 character in the old text). The parse observer retries.
        if !self.matches_source(&parsed, cx) {
            return;
        }
        // A formula or table cell cannot be reconstructed from its caret alone.
        // Delay creating the editable excerpt until this window owns the document.
        if let Some(pending) = self.writing.pending_selection.take()
            && let Some(snapshot) = self.writing.snapshot(&parsed)
            && snapshot.can_resolve(&pending.excerpt.start)
            && snapshot.can_resolve(&pending.excerpt.end)
            && snapshot.can_resolve(&pending.selection.start)
            && snapshot.can_resolve(&pending.selection.end)
        {
            let start = pending.excerpt.start.to_offset(snapshot);
            let end = pending.excerpt.end.to_offset(snapshot);
            let tail = pending.selection.start.to_offset(snapshot);
            let head = pending.selection.end.to_offset(snapshot);
            if start <= tail.min(head) && tail.max(head) <= end {
                self.edit_content(
                    tail.min(head),
                    Some((start..end, pending.content)),
                    &parsed,
                    window,
                    cx,
                );
                if let Some(editor) = self.writing.active_editor() {
                    Self::select_source_range(editor, tail - start..head - start, window, cx);
                }
                return;
            }
        }
        let Some(owner) = self
            .active_editor
            .as_ref()
            .map(|state| state.editor.clone())
        else {
            return;
        };
        let offset = self
            .active_source_index
            .unwrap_or(0)
            .min(parsed.source().len());
        let range = Self::document_selection(&owner, cx)
            .filter(|range| range.start.min(range.end) == offset)
            .unwrap_or(offset..offset);
        self.edit_selection(range, &parsed, window, cx);
    }

    pub(super) fn edit_selection(
        &mut self,
        range: Range<usize>,
        parsed: &ParsedMarkdown,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let start = range.start.min(range.end);
        let end = range.start.max(range.end);
        if end > parsed.source().len()
            || !parsed.source().is_char_boundary(end)
            || !parsed.source().is_char_boundary(start)
        {
            return;
        }
        if start == end {
            self.edit_block(start, parsed, window, cx);
            return;
        }
        let first = block_range(parsed, start);
        if end > first.end {
            let last = block_range(parsed, end.saturating_sub(1));
            self.edit_content(
                start,
                Some((first.start..last.end, Content::Block)),
                parsed,
                window,
                cx,
            );
        } else {
            self.edit_block(start, parsed, window, cx);
        }
        if let Some(anchors) = &self.writing.range
            && let Some(snapshot) = self.writing.snapshot(parsed)
            && let Some(writer) = self.writing.active_editor()
        {
            let origin = anchors.start.to_offset(snapshot);
            if start >= origin && end <= anchors.end.to_offset(snapshot) {
                Self::select_source_range(
                    writer,
                    range.start - origin..range.end - origin,
                    window,
                    cx,
                );
            }
        }
    }

    fn document_selection(editor: &Entity<Editor>, cx: &mut App) -> Option<Range<usize>> {
        editor.update(cx, |editor, cx| {
            let display = editor.display_snapshot(cx);
            let selection = editor.selections.newest::<MultiBufferOffset>(&display);
            let snapshot = display.buffer_snapshot();
            let (_, tail) = snapshot.point_to_buffer_offset(selection.tail())?;
            let (_, head) = snapshot.point_to_buffer_offset(selection.head())?;
            Some(tail.0..head.0)
        })
    }

    fn select_source_range(
        editor: &Entity<Editor>,
        range: Range<usize>,
        window: &mut Window,
        cx: &mut App,
    ) {
        editor.update(cx, |editor, cx| {
            editor.change_selections(
                SelectionEffects::scroll(Autoscroll::fit()),
                window,
                cx,
                |selections| {
                    selections.select_ranges([
                        MultiBufferOffset(range.start)..MultiBufferOffset(range.end)
                    ]);
                },
            );
        });
    }

    pub(super) fn set_document_mode(
        &mut self,
        mode: MarkdownOpenMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(owner) = self
            .active_editor
            .as_ref()
            .map(|state| state.editor.clone())
        else {
            return;
        };
        if self.mode != MarkdownPreviewMode::Default
            || mode == self.writing.mode()
            || (mode == MarkdownOpenMode::Write && owner.read(cx).read_only(cx))
        {
            return;
        }
        let changes_search_target =
            self.writing.source.is_some() || mode == MarkdownOpenMode::Source;
        self.flush_language_picker(window, cx);
        self.set_outline_open(false, cx);
        self.hovered_url = None;
        let rendered_selection = self.reader_selection.take().and_then(|selection| {
            self.matches_source(&self.markdown.read(cx).parsed_markdown_snapshot(), cx)
                .then(|| {
                    if selection.reversed {
                        selection.range.end..selection.range.start
                    } else {
                        selection.range
                    }
                })
        });
        let selection = self
            .writing
            .source
            .as_ref()
            .or_else(|| self.writing.active_editor())
            .and_then(|editor| Self::document_selection(editor, cx))
            .or(rendered_selection);
        // Context menus temporarily select their target in the backing editor.
        // Only transfer a real selection from the visible surface.
        if selection.is_none()
            && self.writing.mode() == MarkdownOpenMode::Preview
            && let Some(offset) = self.active_source_index
            && self.matches_source(&self.markdown.read(cx).parsed_markdown_snapshot(), cx)
        {
            Self::select_source_range(&owner, offset..offset, window, cx);
        }
        if let Some(range) = selection {
            let offset = range.start.min(range.end);
            Self::select_source_range(&owner, range, window, cx);
            self.sync_preview_to_source_index(offset, true, cx);
        }
        self.apply_document_mode(mode, window, cx);
        if self.pending_update_task.is_some() {
            self.update_markdown_from_active_editor(false, true, window, cx);
        }
        if let Some(source) = &self.writing.source {
            window.focus(&source.focus_handle(cx), cx);
        } else {
            window.focus(&self.focus_handle, cx);
            if self.writing.needs_initial_block {
                self.open_initial_block(window, cx);
            }
        }
        if changes_search_target {
            // Search bars retain the active item's search handle. Rebind after this
            // update so Find/Replace operates on the visible source editor.
            let workspace = self.workspace.clone();
            let id = cx.entity_id();
            window.defer(cx, move |window, cx| {
                let Some(pane) = workspace
                    .upgrade()
                    .and_then(|workspace| workspace.read(cx).pane_for_item_id(id))
                else {
                    return;
                };
                let Some(item) = pane
                    .read(cx)
                    .active_item()
                    .filter(|item| item.item_id() == id)
                else {
                    return;
                };
                let toolbar = pane.read(cx).toolbar().clone();
                toolbar.update(cx, |toolbar, cx| {
                    toolbar.set_active_item(Some(item.as_ref()), window, cx)
                });
            });
        }
    }

    pub(super) fn enforce_read_only(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.writing.enabled
            && self
                .active_editor
                .as_ref()
                .is_some_and(|state| state.editor.read(cx).read_only(cx))
        {
            if let Some(editor) = &self.writing.editor {
                editor.update(cx, |editor, _| editor.set_read_only(true));
                if editor.focus_handle(cx).contains_focused(window, cx) {
                    window.focus(&self.focus_handle, cx);
                }
            }
            self.writing.language_picker = None;
            self.writing.enabled = false;
            self.writing.needs_initial_block = false;
            self.writing.range = None;
            cx.emit(MarkdownPreviewEvent::DocumentModeChanged);
        }
    }

    pub(super) fn toggle_writing_mode(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let mode = if self.writing.enabled {
            MarkdownOpenMode::Preview
        } else {
            MarkdownOpenMode::Write
        };
        self.set_document_mode(mode, window, cx);
    }
}
