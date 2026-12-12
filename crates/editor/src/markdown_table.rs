use gpui::{App, Context, WeakEntity, Window};
use multi_buffer::{MultiBufferOffset, MultiBufferSnapshot, ToOffset as _};
use ui::ContextMenu;

use crate::Editor;

pub(super) type RevealSelection =
    std::rc::Rc<dyn Fn(Vec<std::ops::Range<MultiBufferOffset>>, &mut Window, &mut App)>;

#[derive(Clone, Copy, PartialEq)]
enum Operation {
    RowAbove,
    RowBelow,
    RemoveRow,
    MoveRowTo(usize),
    MoveRowUp,
    MoveRowDown,
    DuplicateRow,
    ColumnLeft,
    ColumnRight,
    RemoveColumn,
    MoveColumnTo(usize),
    MoveColumnLeft,
    MoveColumnRight,
    DuplicateColumn,
    Align(&'static str),
}

const COMMANDS: &[(Operation, &str)] = &[
    (Operation::RowAbove, "Insert Row Above"),
    (Operation::RowBelow, "Insert Row Below"),
    (Operation::MoveRowUp, "Move Row Up"),
    (Operation::MoveRowDown, "Move Row Down"),
    (Operation::DuplicateRow, "Duplicate Row"),
    (Operation::RemoveRow, "Delete Row"),
    (Operation::ColumnLeft, "Insert Column Left"),
    (Operation::ColumnRight, "Insert Column Right"),
    (Operation::MoveColumnLeft, "Move Column Left"),
    (Operation::MoveColumnRight, "Move Column Right"),
    (Operation::DuplicateColumn, "Duplicate Column"),
    (Operation::RemoveColumn, "Delete Column"),
    (Operation::Align("---"), "Default Alignment"),
    (Operation::Align(":---"), "Align Column Left"),
    (Operation::Align(":---:"), "Align Column Center"),
    (Operation::Align("---:"), "Align Column Right"),
];

#[derive(Clone)]
struct Row {
    prefix: String,
    leading_pipe: bool,
    cells: Vec<String>,
    trailing_pipe: bool,
    suffix: String,
}

impl Row {
    fn parse(source: &str, container: &str) -> Option<Self> {
        let trimmed = source.trim_matches([' ', '\t']);
        if trimmed.is_empty() {
            return None;
        }
        let indent = source.len() - source.trim_start_matches([' ', '\t']).len();
        let mut cells = Vec::new();
        let mut start = 0;
        let mut escaped = false;
        for (byte, ch) in trimmed.char_indices() {
            if ch == '|' && !escaped {
                cells.push(trimmed.get(start..byte)?.to_owned());
                start = byte + 1;
            }
            escaped = ch == '\\' && !escaped;
        }
        cells.push(trimmed.get(start..)?.to_owned());
        let leading_pipe = trimmed.starts_with('|');
        let trailing_pipe = start == trimmed.len();
        if leading_pipe {
            cells.remove(0);
        }
        if trailing_pipe {
            cells.pop();
        }
        Some(Self {
            prefix: format!("{container}{}", source.get(..indent)?),
            leading_pipe,
            cells,
            trailing_pipe,
            suffix: source.get(indent + trimmed.len()..)?.into(),
        })
    }

    fn cell_start(&self, col: usize) -> usize {
        self.prefix.len()
            + usize::from(self.leading_pipe)
            + self
                .cells
                .iter()
                .take(col)
                .map(|cell| cell.len() + 1)
                .sum::<usize>()
    }

    fn serialize(&self) -> String {
        let mut line = self.prefix.clone();
        if self.leading_pipe {
            line.push('|');
        }
        line.push_str(&self.cells.join("|"));
        if self.trailing_pipe {
            line.push('|');
        }
        line.push_str(&self.suffix);
        line
    }
}

struct Table {
    start: usize,
    end: usize,
    rows: Vec<Row>,
    row: usize,
    col: usize,
}

impl Table {
    fn at(snapshot: &MultiBufferSnapshot, cursor: MultiBufferOffset) -> Option<Self> {
        let (buffer, source_cursor) = snapshot.point_to_buffer_offset(cursor)?;
        let mut range = source_cursor.0..source_cursor.0;
        let table = loop {
            let node = buffer.syntax_ancestor(range.clone())?;
            if node.kind() == "pipe_table" {
                break node;
            }
            let parent = node.byte_range();
            if range == parent {
                return None;
            }
            range = parent;
        };
        let mut walker = table.walk();
        let row_nodes = table
            .named_children(&mut walker)
            .filter(|node| {
                matches!(
                    node.kind(),
                    "pipe_table_header" | "pipe_table_delimiter_row" | "pipe_table_row"
                )
            })
            .collect::<Vec<_>>();
        let first = row_nodes.first()?;
        let last = row_nodes.last()?;
        let source_start = first.start_byte();
        let source_end = last.end_byte();
        if !(source_start..=source_end).contains(&source_cursor.0) {
            return None;
        }
        let start = cursor.0.checked_sub(source_cursor.0 - source_start)?;
        let end = start.checked_add(source_end - source_start)?;
        if end > snapshot.len().0 {
            return None;
        }
        let (_, mapped) =
            snapshot.range_to_buffer_range(MultiBufferOffset(start)..MultiBufferOffset(end))?;
        if mapped.start != source_start || mapped.end != source_end {
            return None;
        }
        let mut rows = Vec::with_capacity(row_nodes.len());
        let mut cursor_cell = None;
        let mut previous_end = source_start;
        for (row_index, node) in row_nodes.into_iter().enumerate() {
            let prefix_start = if row_index == 0 {
                previous_end
            } else {
                previous_end + 1
            };
            if prefix_start > node.start_byte() {
                return None;
            }
            let container: String = buffer
                .text_for_range(prefix_start..node.start_byte())
                .collect();
            if container.contains('\n') {
                return None;
            }
            let source: String = buffer.text_for_range(node.byte_range()).collect();
            let row = Row::parse(&source, &container)?;
            if (node.start_byte()..=node.end_byte()).contains(&source_cursor.0) {
                let column = source_cursor.0 - prefix_start;
                let mut cell_start = row.cell_start(0);
                let cell_index = row
                    .cells
                    .iter()
                    .position(|cell| {
                        cell_start += cell.len() + 1;
                        column < cell_start
                    })
                    .unwrap_or(row.cells.len().saturating_sub(1));
                cursor_cell = Some((row_index, cell_index));
            }
            previous_end = node.end_byte();
            rows.push(row);
        }
        let columns = rows.get(1)?.cells.len();
        if columns == 0 || rows.first()?.cells.len() != columns {
            return None;
        }
        let (row, col) = cursor_cell?;
        Some(Self {
            start,
            end,
            rows,
            row,
            col: col.min(columns - 1),
        })
    }

    fn cells_on_axis(&self, axis: markdown::TableAxis) -> Vec<std::ops::Range<MultiBufferOffset>> {
        let mut offset = self.start;
        let mut selection = Vec::new();
        for (row_index, row) in self.rows.iter().enumerate() {
            if row_index != 1 {
                let mut start = offset + row.cell_start(0);
                for (col_index, cell) in row.cells.iter().enumerate() {
                    if match axis {
                        markdown::TableAxis::Row => self.row == row_index,
                        markdown::TableAxis::Column => self.col == col_index,
                    } {
                        let text = cell.trim();
                        let left = start + cell.len() - cell.trim_start().len();
                        selection
                            .push(MultiBufferOffset(left)..MultiBufferOffset(left + text.len()));
                    }
                    start += cell.len() + 1;
                }
            }
            offset += row.serialize().len() + 1;
        }
        selection
    }

    fn allowed(&self, operation: Operation) -> bool {
        match operation {
            Operation::MoveRowTo(to) => self.row >= 2 && to >= 2 && to < self.rows.len(),
            Operation::MoveColumnTo(to) => {
                self.rows.first().is_some_and(|row| to < row.cells.len())
            }
            Operation::MoveRowUp => self.row > 2,
            Operation::MoveRowDown => self.row >= 2 && self.row + 1 < self.rows.len(),
            Operation::DuplicateRow => self.row != 1,
            Operation::MoveColumnLeft => self.col > 0,
            Operation::MoveColumnRight => self
                .rows
                .first()
                .is_some_and(|row| self.col + 1 < row.cells.len()),
            Operation::RemoveRow | Operation::RowAbove => self.row >= 2,
            Operation::RemoveColumn => self.rows.first().is_some_and(|row| row.cells.len() > 1),
            _ => true,
        }
    }

    fn transform(&mut self, operation: Operation) -> Option<(String, usize)> {
        if !self.allowed(operation) {
            return None;
        }
        let count = self.rows.first()?.cells.len();
        match operation {
            Operation::MoveRowTo(target) => {
                let row = self.rows.remove(self.row);
                self.rows.insert(target, row);
                self.row = target;
            }
            Operation::MoveColumnTo(target) => {
                for row in &mut self.rows {
                    let width = self.col.max(target) + 1;
                    if row.cells.len() < width {
                        row.cells.resize(width, "  ".into());
                    }
                    let column = row.cells.remove(self.col);
                    row.cells.insert(target, column);
                }
                self.col = target;
            }
            Operation::DuplicateRow => {
                let mut row = self.rows.get(self.row)?.clone();
                row.prefix = self.rows.get(1)?.prefix.clone();
                self.row = self.row.max(1) + 1;
                self.rows.insert(self.row, row);
            }
            Operation::MoveRowUp | Operation::MoveRowDown => {
                let target = if operation == Operation::MoveRowUp {
                    self.row - 1
                } else {
                    self.row + 1
                };
                self.rows.swap(self.row, target);
                self.row = target;
            }
            Operation::DuplicateColumn => {
                for row in &mut self.rows {
                    let value = row
                        .cells
                        .get(self.col)
                        .cloned()
                        .unwrap_or_else(|| "  ".into());
                    if row.cells.len() < self.col + 1 {
                        row.cells.resize(self.col + 1, "  ".into());
                    }
                    row.cells.insert(self.col + 1, value);
                }
                self.col += 1;
            }
            Operation::MoveColumnLeft | Operation::MoveColumnRight => {
                let target = if operation == Operation::MoveColumnLeft {
                    self.col - 1
                } else {
                    self.col + 1
                };
                for row in &mut self.rows {
                    let width = self.col.max(target) + 1;
                    if row.cells.len() < width {
                        row.cells.resize(width, "  ".into());
                    }
                    row.cells.swap(self.col, target);
                }
                self.col = target;
            }
            Operation::RowBelow | Operation::RowAbove => {
                let target = if operation == Operation::RowAbove {
                    self.row
                } else {
                    self.row.max(1) + 1
                };
                let separator = self.rows.get(1)?;
                let row = Row {
                    prefix: separator.prefix.clone(),
                    leading_pipe: true,
                    cells: vec!["  ".into(); count],
                    trailing_pipe: true,
                    suffix: String::new(),
                };
                self.rows.insert(target, row);
                self.row = target;
            }
            Operation::RemoveRow => {
                self.rows.remove(self.row);
                self.row = if self.rows.len() == 2 {
                    0
                } else {
                    self.row.min(self.rows.len() - 1)
                };
            }
            Operation::ColumnLeft | Operation::ColumnRight => {
                let target = self.col + usize::from(operation == Operation::ColumnRight);
                for (index, row) in self.rows.iter_mut().enumerate() {
                    if row.cells.len() < target {
                        row.cells.resize(target, "  ".to_owned());
                    }
                    row.cells.insert(
                        target,
                        if index == 1 {
                            " --- ".into()
                        } else {
                            "  ".into()
                        },
                    );
                    // A blank first/last cell next to an optional pipe is otherwise parsed as an outer pipe.
                    if target == 0 {
                        row.leading_pipe = true;
                    }
                    if target + 1 == row.cells.len() {
                        row.trailing_pipe = true;
                    }
                }
                self.col = target;
            }
            Operation::RemoveColumn => {
                for row in &mut self.rows {
                    if self.col < row.cells.len() {
                        row.cells.remove(self.col);
                    }
                    if row.cells.len() <= 1 {
                        row.leading_pipe = true;
                        row.trailing_pipe = true;
                        if row.cells.is_empty() {
                            row.cells.push("  ".into());
                        }
                    }
                }
                self.col = self.col.min(count - 2);
            }
            Operation::Align(rule) => {
                let cell = self.rows.get_mut(1)?.cells.get_mut(self.col)?;
                let trimmed = cell.trim();
                let left = cell.find(trimmed)?;
                let right = left + trimmed.len();
                cell.replace_range(left..right, rule);
            }
        }
        let mut result = String::new();
        let mut cursor = 0;
        for (i, row) in self.rows.iter().enumerate() {
            if i > 0 {
                result.push('\n');
            }
            if i == self.row {
                let column = self.col.min(row.cells.len().saturating_sub(1));
                cursor = result.len()
                    + row.cell_start(column)
                    + row
                        .cells
                        .get(column)
                        .map_or(0, |s| usize::from(s.starts_with(' ')));
            }
            result.push_str(&row.serialize());
        }
        Some((result, cursor))
    }
}

pub(super) fn append_markdown_table_menu(
    editor: &Editor,
    handle: WeakEntity<Editor>,
    menu: ContextMenu,
    cx: &App,
) -> ContextMenu {
    if !editor.can_use_markdown_tools(cx) {
        return menu;
    }
    let snapshot = editor.buffer.read(cx).read(cx);
    let selection = editor.selections.newest_anchor();
    let position = selection.head();
    if let Some((source, reveal)) = &editor.markdown_table_source {
        let Some(source) = source.upgrade() else {
            return menu;
        };
        let reveal = reveal.clone();
        let Some((anchor, single)) = snapshot.anchor_to_buffer_anchor(position) else {
            return menu;
        };
        let target = source.read(cx);
        if target.read_only(cx) {
            return menu;
        }
        let source_snapshot = target.buffer.read(cx).read(cx);
        if source_snapshot
            .as_singleton()
            .is_none_or(|buffer| buffer.remote_id() != single.remote_id())
        {
            return menu;
        }
        let offset = MultiBufferOffset(language::ToOffset::to_offset(&anchor, single));
        let Some(table) = Table::at(&source_snapshot, offset) else {
            return menu;
        };
        let anchor = source_snapshot.anchor_before(offset);
        let handle = source.downgrade();
        return menu.submenu(ui::t("Table"), move |menu, _, _| {
            build_actions(menu, &table, &handle, anchor, None, Some(reveal.clone()))
        });
    }
    let Some(table) = Table::at(&snapshot, position.to_offset(&snapshot)) else {
        return menu;
    };
    if selection.start.to_offset(&snapshot).0 < table.start
        || selection.end.to_offset(&snapshot).0 > table.end
    {
        return menu;
    }
    menu.submenu(ui::t("Table"), move |menu, _, _| {
        build_actions(menu, &table, &handle, position, None, None)
    })
}

fn build_actions(
    mut menu: ContextMenu,
    table: &Table,
    handle: &WeakEntity<Editor>,
    position: multi_buffer::Anchor,
    axis: Option<markdown::TableAxis>,
    reveal: Option<RevealSelection>,
) -> ContextMenu {
    for (select_axis, label) in [
        (markdown::TableAxis::Row, "Select Row"),
        (markdown::TableAxis::Column, "Select Column"),
    ] {
        if axis.is_some_and(|axis| axis != select_axis) {
            continue;
        }
        let handle = handle.clone();
        let reveal = reveal.clone();
        menu = menu.entry(ui::t(label), None, move |window, cx| {
            let Some(editor) = handle.upgrade() else {
                return;
            };
            let snapshot = editor.read(cx).buffer.read(cx).snapshot(cx);
            if !position.is_valid(&snapshot) {
                return;
            }
            let Some(table) = Table::at(&snapshot, position.to_offset(&snapshot)) else {
                return;
            };
            let selection = table.cells_on_axis(select_axis);
            if selection.is_empty() {
                return;
            }
            if let Some(reveal) = &reveal {
                reveal(selection, window, cx);
            } else {
                editor.update(cx, |editor, cx| {
                    editor.change_selections(
                        crate::SelectionEffects::no_scroll(),
                        window,
                        cx,
                        |s| s.select_ranges(selection),
                    )
                });
            }
        });
    }
    menu = menu.separator();
    for &(operation, label) in COMMANDS {
        let is_row = matches!(
            operation,
            Operation::RowAbove
                | Operation::RowBelow
                | Operation::RemoveRow
                | Operation::DuplicateRow
                | Operation::MoveRowUp
                | Operation::MoveRowDown
        );
        if axis.is_some_and(|axis| (axis == markdown::TableAxis::Row) != is_row)
            || !table.allowed(operation)
        {
            continue;
        }
        let handle = handle.clone();
        menu = menu.entry(ui::t(label), None, move |window, cx| {
            if let Some(editor) = handle.upgrade() {
                editor.update(cx, |editor, cx| {
                    editor.apply_table_operation(position, operation, window, cx)
                });
            }
        });
    }
    menu
}

impl Editor {
    pub fn move_markdown_table_axis(
        &mut self,
        from: usize,
        to: usize,
        axis: markdown::TableAxis,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.read_only(cx) {
            return;
        }
        let snapshot = self.buffer.read(cx).snapshot(cx);
        let (Some(source), Some(target)) = (
            Table::at(&snapshot, MultiBufferOffset(from)),
            Table::at(&snapshot, MultiBufferOffset(to)),
        ) else {
            return;
        };
        if source.start != target.start {
            return;
        }
        let operation = match axis {
            markdown::TableAxis::Row => Operation::MoveRowTo(target.row),
            markdown::TableAxis::Column => Operation::MoveColumnTo(target.col),
        };
        let anchor = snapshot.anchor_before(MultiBufferOffset(from));
        self.apply_table_operation(anchor, operation, window, cx);
    }

    pub fn markdown_table_axis_menu(
        &self,
        offset: usize,
        axis: markdown::TableAxis,
        reveal: impl Fn(Vec<std::ops::Range<MultiBufferOffset>>, &mut Window, &mut App) + 'static,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<gpui::Entity<ContextMenu>> {
        if self.read_only(cx) {
            return None;
        }
        let snapshot = self.buffer.read(cx).snapshot(cx);
        let offset = MultiBufferOffset(offset);
        if offset > snapshot.len() {
            return None;
        }
        let table = Table::at(&snapshot, offset)?;
        let anchor = snapshot.anchor_before(offset);
        let handle = cx.weak_entity();
        Some(ContextMenu::build(window, cx, move |menu, _, _| {
            build_actions(
                menu,
                &table,
                &handle,
                anchor,
                Some(axis),
                Some(std::rc::Rc::new(reveal)),
            )
        }))
    }

    fn apply_table_operation(
        &mut self,
        position: multi_buffer::Anchor,
        operation: Operation,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.read_only(cx) {
            return;
        }
        let snapshot = self.buffer.read(cx).snapshot(cx);
        if !position.is_valid(&snapshot) {
            return;
        }
        let Some(mut table) = Table::at(&snapshot, position.to_offset(&snapshot)) else {
            return;
        };
        let Some((replacement, cursor)) = table.transform(operation) else {
            return;
        };
        let start = table.start;
        let original: String = snapshot
            .text_for_range(MultiBufferOffset(start)..MultiBufferOffset(table.end))
            .collect();
        let edits = language::text_diff(&original, &replacement)
            .into_iter()
            .map(|(range, text)| {
                (
                    MultiBufferOffset(start + range.start)..MultiBufferOffset(start + range.end),
                    text,
                )
            });
        self.finalize_last_transaction(cx);
        self.transact(window, cx, |editor, window, cx| {
            editor.edit(edits, cx);
            let caret = MultiBufferOffset(start + cursor);
            editor.change_selections(Default::default(), window, cx, |s| {
                s.select_ranges([caret..caret])
            });
        });
        self.finalize_last_transaction(cx);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table(row: usize, col: usize) -> Table {
        let rows = [
            "| A | B |",
            "| --- | :---: |",
            "| 中\\|文 | `x\\|y` |",
            "| z |",
        ]
        .iter()
        .map(|line| Row::parse(line, "> ").expect("valid row"))
        .collect();
        Table {
            rows,
            row,
            col,
            start: 0,
            end: 0,
        }
    }

    #[gpui::test]
    async fn markdown_table_native_editor_uses_tree_and_undo(cx: &mut gpui::TestAppContext) {
        crate::editor_tests::init_test(cx, |_| {});
        let mut cx = crate::test::editor_test_context::EditorTestContext::new(cx).await;
        let language = languages::language("markdown", tree_sitter_md::LANGUAGE.into());
        cx.update_buffer(|buffer, cx| buffer.set_language(Some(language), cx));
        let original = "before\n\n| A | B |\n| --- | --- |\n| 甲\\|乙 | ˇ丙 |\n\nafter";
        cx.set_state(original);
        cx.run_until_parked();
        cx.update_editor(|editor, window, cx| {
            let caret = editor.selections.newest_anchor().head();
            editor.apply_table_operation(caret, Operation::Align(":---:"), window, cx);
        });
        cx.assert_editor_state("before\n\n| A | B |\n| --- | :---: |\n| 甲\\|乙 | ˇ丙 |\n\nafter");
        cx.update_editor(|editor, window, cx| editor.undo(&crate::Undo, window, cx));
        cx.assert_editor_state(original);
        cx.update_editor(|editor, window, cx| {
            editor.set_read_only(true);
            let caret = editor.selections.newest_anchor().head();
            editor.apply_table_operation(caret, Operation::RemoveColumn, window, cx);
        });
        cx.assert_editor_state(original);
    }

    #[test]
    fn markdown_table_keeps_escaped_pipes_and_containers() {
        let (text, cursor) = table(2, 1).transform(Operation::ColumnLeft).unwrap();
        assert!(text.contains("> | 中\\|文 |  | `x\\|y` |"));
        assert_eq!(text.as_bytes().get(cursor), Some(&b' '));
        let (text, _) = table(2, 0).transform(Operation::Align("---:")).unwrap();
        assert!(text.contains("> | ---: | :---: |"));
    }

    #[test]
    fn markdown_table_moves_columns_with_alignment_and_rows_with_contents() {
        let (moved, _) = table(2, 0).transform(Operation::MoveColumnRight).unwrap();
        assert!(moved.contains("> | B | A |\n> | :---: | --- |"));
        assert!(moved.contains("> | `x\\|y` | 中\\|文 |"));
        let (moved, _) = table(2, 0).transform(Operation::MoveRowDown).unwrap();
        assert!(moved.ends_with("> | z |\n> | 中\\|文 | `x\\|y` |"));
        assert!(table(2, 0).transform(Operation::MoveRowUp).is_none());
        assert!(table(0, 0).transform(Operation::MoveColumnLeft).is_none());
    }

    #[test]
    fn markdown_table_row_edits_keep_header_and_delimiter_together() {
        let (text, _) = table(0, 0).transform(Operation::RowBelow).unwrap();
        assert!(text.lines().nth(2).unwrap().starts_with("> |  |  |"));
        assert!(table(0, 0).transform(Operation::RemoveRow).is_none());
        let (text, _) = table(3, 0).transform(Operation::RemoveRow).unwrap();
        assert_eq!(text.lines().count(), 3);
        let (text, _) = table(2, 1).transform(Operation::RemoveColumn).unwrap();
        assert!(text.contains("> | 中\\|文 |"));
    }
}
