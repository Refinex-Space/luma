use super::*;
use agent_content::{control, control_id};
use table_controls::Cell as TableCell;
use unicode_width::UnicodeWidthStr;

#[derive(Clone, Copy)]
pub(super) struct CellSelection {
    anchor: TableCell,
    head: TableCell,
}

impl CellSelection {
    pub(super) fn table(&self) -> usize {
        self.head.table
    }

    fn contains(&self, cell: TableCell) -> bool {
        self.head.table == cell.table
            && (self.head.row.min(self.anchor.row)..=self.head.row.max(self.anchor.row))
                .contains(&cell.row)
            && (self.head.column.min(self.anchor.column)..=self.head.column.max(self.anchor.column))
                .contains(&cell.column)
    }
}

#[derive(Debug)]
pub(super) struct AgentTable {
    range: Range<usize>,
    columns: Vec<Alignment>,
    widths: Vec<usize>,
    cells: Vec<Range<usize>>,
}

impl AgentTable {
    fn rows(&self) -> usize {
        self.cells
            .len()
            .checked_div(self.columns.len())
            .unwrap_or_default()
    }

    fn cell_text(&self, parsed: &ParsedMarkdown, cell: usize, raw: bool) -> Option<String> {
        let events = self.cells.get(cell)?.clone();
        if raw {
            let (span, _) = parsed.events.get(events.start)?;
            return Some(parsed.source.get(span.clone())?.trim().to_owned());
        }
        let mut content = String::new();
        for (span, event) in parsed.events.get(events)? {
            match event {
                MarkdownEvent::Text
                | MarkdownEvent::Code
                | MarkdownEvent::Math { .. }
                | MarkdownEvent::FootnoteReference(_) => {
                    content.push_str(parsed.source.get(span.clone())?)
                }
                MarkdownEvent::SubstitutedText(text) | MarkdownEvent::SubstitutedCode(text) => {
                    content.push_str(text)
                }
                MarkdownEvent::SoftBreak | MarkdownEvent::HardBreak => content.push(' '),
                _ => {}
            }
        }
        Some(content.trim().replace(['\n', '\r', '\t'], " "))
    }

    fn export(
        &self,
        parsed: &ParsedMarkdown,
        selected: Option<CellSelection>,
        markdown: bool,
    ) -> Option<String> {
        let selected = selected.filter(|range| range.head.table == self.range.start);
        if markdown && selected.is_none() {
            return Some(
                parsed
                    .source
                    .get(self.range.clone())?
                    .trim_end_matches(['\n', '\r'])
                    .to_owned(),
            );
        }
        let (rows, columns) = if let Some(CellSelection { anchor, head }) = selected {
            (
                anchor.row.min(head.row)..anchor.row.max(head.row) + 1,
                anchor.column.min(head.column)..anchor.column.max(head.column) + 1,
            )
        } else {
            (0..self.rows(), 0..self.columns.len())
        };
        if rows.end > self.rows() || columns.end > self.columns.len() {
            return None;
        }

        let mut lines = Vec::new();
        for (index, row) in rows.enumerate() {
            let cells = columns
                .clone()
                .map(|column| self.cell_text(parsed, row * self.columns.len() + column, markdown))
                .collect::<Option<Vec<_>>>()?;
            if markdown {
                lines.push(format!("| {} |", cells.join(" | ")));
                if index == 0 {
                    let delimiters = self
                        .columns
                        .get(columns.clone())?
                        .iter()
                        .map(|column| match column {
                            Alignment::Right => "---:",
                            Alignment::Center => ":---:",
                            Alignment::Left => ":---",
                            Alignment::None => "---",
                        })
                        .collect::<Vec<_>>();
                    lines.push(format!("| {} |", delimiters.join(" | ")));
                }
            } else {
                lines.push(cells.join("\t"));
            }
        }
        Some(lines.join("\n"))
    }

    pub(super) fn total_width(&self, font_size: Pixels) -> Pixels {
        (0..self.columns.len()).fold(px(2.), |sum, column| sum + self.width(column, font_size))
    }

    pub(super) fn width(&self, column: usize, font_size: Pixels) -> Pixels {
        // Headers are complete by the time CommonMark promotes a paragraph to a table.
        // Later rows may wrap, but cannot move columns while the reply streams.
        let width = self.widths.get(column).copied().unwrap_or(12);
        font_size * (width as f32 * 0.6 + 1.5)
    }
}

pub(super) fn collect(
    source: &str,
    events: &[(Range<usize>, MarkdownEvent)],
    retained_events: usize,
) -> BTreeMap<usize, Arc<AgentTable>> {
    let mut tables = BTreeMap::default();
    let mut table = None;
    let mut start_cell = 0;
    for (index, (range, event)) in events.iter().enumerate().skip(retained_events) {
        match event {
            MarkdownEvent::Start(MarkdownTag::Table(columns)) => {
                table = Some(AgentTable {
                    range: range.clone(),
                    columns: columns.clone(),
                    widths: Vec::with_capacity(columns.len()),
                    cells: Vec::new(),
                });
            }
            MarkdownEvent::Start(MarkdownTag::TableCell) => {
                start_cell = index;
                if let Some(table) = table.as_mut()
                    && table.widths.len() < table.columns.len()
                {
                    let width = source.get(range.clone()).unwrap_or_default().trim().width();
                    table.widths.push((width + 4).clamp(11, 27));
                }
            }
            MarkdownEvent::End(MarkdownTagEnd::TableCell) => {
                if let Some(table) = table.as_mut() {
                    table.cells.push(start_cell..index);
                }
            }
            MarkdownEvent::End(MarkdownTagEnd::Table) => {
                if let Some(table) = table.take()
                    && table.rows() > 0
                {
                    tables.insert(table.range.start, Arc::new(table));
                }
            }
            _ => {}
        }
    }
    tables
}

impl Markdown {
    pub(super) fn copy_table(&self, offset: usize, markdown: bool, cx: &mut App) {
        let parsed = &self.parsed_markdown;
        if let Some(table) = parsed.agent_tables.get(&offset)
            && self.source.get(table.range.clone()) == parsed.source.get(table.range.clone())
            && let Some(text) = table.export(parsed, self.selected_cells, markdown)
        {
            cx.write_to_clipboard(ClipboardItem::new_string(text));
        }
    }

    pub(super) fn copy_selected_cells(&self, markdown: bool, cx: &mut App) -> bool {
        if let Some(selected) = self.selected_cells {
            self.copy_table(selected.head.table, markdown, cx);
            return true;
        }
        false
    }

    fn select_cell(
        &mut self,
        cell: TableCell,
        extend: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let anchor = self
            .selected_cells
            .filter(|selection| extend && selection.head.table == cell.table)
            .map_or(cell, |selection| selection.anchor);
        self.selected_cells = Some(CellSelection { anchor, head: cell });
        self.selection = Selection::default();
        self.pressed_link = None;
        self.pressed_footnote_ref = None;
        window.focus(&self.focus_handle, cx);
        cx.notify();
    }

    fn move_cell(
        &mut self,
        event: &gpui::KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(mut cell) = self.selected_cells.map(|selected| selected.head) else {
            return;
        };
        let Some(table) = self.parsed_markdown.agent_tables.get(&cell.table) else {
            return;
        };
        match event.keystroke.key.as_str() {
            "left" => cell.column = cell.column.saturating_sub(1),
            "right" => cell.column = (cell.column + 1).min(table.columns.len().saturating_sub(1)),
            "up" => cell.row = cell.row.saturating_sub(1),
            "down" => cell.row = (cell.row + 1).min(table.rows().saturating_sub(1)),
            "escape" => {
                self.selected_cells = None;
                cx.notify();
                cx.stop_propagation();
                return;
            }
            _ => return,
        }
        self.select_cell(cell, event.keystroke.modifiers.shift, window, cx);
        self.reveal_cell = Some(cell);
        cx.stop_propagation();
    }
}

impl MarkdownElement {
    pub(super) fn agent_cell_keys(&self, window: &mut Window, cx: &App) {
        if self.markdown.read(cx).selected_cells.is_none() {
            return;
        }
        let markdown = self.markdown.clone();
        window.on_key_event(move |event: &gpui::KeyDownEvent, phase, window, cx| {
            if phase.bubble() && markdown.read(cx).focus_handle.is_focused(window) {
                markdown.update(cx, |markdown, cx| markdown.move_cell(event, window, cx));
            }
        });
    }

    pub(super) fn agent_table_header(&self, offset: usize, cx: &App) -> Div {
        let state = self.markdown.read(cx);
        let selection = state
            .selected_cells
            .filter(|selection| selection.head.table == offset);
        let enlarged = state.enlarged_tables.contains(&offset);
        let markdown = self.markdown.clone();
        let copy = |kind: &'static str, value: &'static str, label: &'static str, raw| {
            let markdown = self.markdown.clone();
            div()
                .debug_selector(move || format!("{kind}-{offset}"))
                .child(
                    Button::new(control_id(&markdown, kind, offset), value)
                        .size(ButtonSize::Compact)
                        .label_size(LabelSize::Small)
                        .tab_index(0_isize)
                        .start_icon(Icon::new(IconName::Copy).size(IconSize::XSmall))
                        .aria_label(label)
                        .tooltip(Tooltip::text(label))
                        .on_click(move |_, _, cx| {
                            markdown
                                .update(cx, |markdown, cx| markdown.copy_table(offset, raw, cx));
                            cx.stop_propagation();
                        }),
                )
        };
        h_flex()
            .w_full()
            .min_w_0()
            .flex_wrap()
            .gap_0p5()
            .mb_1()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(control(
                &self.markdown,
                "agent-table-select",
                offset,
                if selection.is_some() {
                    IconName::Check
                } else {
                    IconName::SelectAll
                },
                if selection.is_some() {
                    ui::t("Clear cell selection")
                } else {
                    ui::t("Select cells")
                },
                move |window, cx| {
                    markdown.update(cx, |markdown, cx| {
                        if selection.is_some() {
                            markdown.selected_cells = None;
                            cx.notify();
                        } else {
                            markdown.select_cell(
                                TableCell {
                                    table: offset,
                                    row: 0,
                                    column: 0,
                                },
                                false,
                                window,
                                cx,
                            );
                        }
                    });
                },
            ))
            .child(div().flex_1())
            .child(copy(
                "agent-table-markdown",
                "Markdown",
                ui::t("Copy as Markdown"),
                true,
            ))
            .child(copy("agent-table-tsv", "TSV", ui::t("Copy as TSV"), false))
            .child(control(
                &self.markdown,
                "agent-table-zoom",
                offset,
                if enlarged {
                    IconName::Minimize
                } else {
                    IconName::Maximize
                },
                if enlarged {
                    ui::t("Restore table size")
                } else {
                    ui::t("Enlarge table")
                },
                {
                    let markdown = self.markdown.clone();
                    move |_, cx| {
                        markdown.update(cx, |markdown, cx| {
                            if !markdown.enlarged_tables.remove(&offset) {
                                markdown.enlarged_tables.insert(offset);
                            }
                            cx.notify();
                        });
                    }
                },
            ))
    }

    pub(super) fn agent_cell(&self, element: Div, cell: TableCell, cx: &mut App) -> Div {
        let Some(selection) = self
            .markdown
            .read(cx)
            .selected_cells
            .filter(|selected| selected.head.table == cell.table)
        else {
            return element;
        };
        let reveal = self.markdown.read(cx).reveal_cell == Some(cell);
        let markdown = self.markdown.clone();
        let drag = self.markdown.clone();
        element
            .cursor_pointer()
            .when(selection.contains(cell), |element| {
                element.bg(cx.theme().colors().element_selected)
            })
            .when(reveal, |element| {
                self.markdown
                    .update(cx, |markdown, _| markdown.reveal_cell = None);
                element.on_children_prepainted(|children, window, _| {
                    if let Some(bounds) = children.first() {
                        window.request_autoscroll(*bounds);
                    }
                })
            })
            .on_mouse_down(MouseButton::Left, move |event, window, cx| {
                markdown.update(cx, |markdown, cx| {
                    markdown.select_cell(cell, event.modifiers.shift, window, cx)
                });
                cx.stop_propagation();
            })
            .on_mouse_move(move |event, window, cx| {
                if event.pressed_button == Some(MouseButton::Left)
                    && drag
                        .read(cx)
                        .selected_cells
                        .is_some_and(|selection| selection.head != cell)
                {
                    drag.update(cx, |markdown, cx| {
                        markdown.select_cell(cell, true, window, cx)
                    });
                }
            })
    }
}
