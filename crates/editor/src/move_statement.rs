use crate::{
    Crease, Editor, SelectionEffects,
    actions::{MoveStatementDown, MoveStatementUp},
    scroll::Autoscroll,
};
use gpui::{App, Context, Window};
use language::{Bias, BufferSnapshot, ParseStatus, Point, Selection};
use multi_buffer::{MultiBufferOffset, ToPoint as _};
use std::ops::Range;

mod java;

#[cfg(test)]
mod tests;

impl Editor {
    pub(crate) fn can_move_statement(&self, cx: &App) -> bool {
        self.mode().is_full()
            && !self.read_only(cx)
            && self.buffer.read(cx).as_singleton().is_some_and(|buffer| {
                let buffer = buffer.read(cx);
                buffer.language().is_some_and(|language| {
                    language.name() == "Java" && language.grammar().is_some()
                })
            })
    }

    pub(crate) fn move_statement_up(
        &mut self,
        _: &MoveStatementUp,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.move_statement(false, window, cx);
    }

    pub(crate) fn move_statement_down(
        &mut self,
        _: &MoveStatementDown,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.move_statement(true, window, cx);
    }

    fn move_statement(&mut self, down: bool, window: &mut Window, cx: &mut Context<Self>) {
        if !self.can_move_statement(cx) {
            return;
        }
        let Some(document) = self.buffer.read(cx).as_singleton() else {
            return;
        };
        if *document.read(cx).parse_status().borrow() != ParseStatus::Idle {
            return;
        }
        let display = self.display_snapshot(cx);
        let buffer = &display.buffer;
        let Some(snapshot) = buffer.as_singleton() else {
            return;
        };
        let original = self.selections.all::<Point>(&display);
        let mut selections = original.clone();
        let Some(changes) = java::plan(snapshot, &mut selections, down, cx) else {
            return;
        };
        if changes.is_empty() {
            return;
        }
        let mut edits = Vec::with_capacity(changes.len());
        let mut unfold = Vec::new();
        let mut refold = Vec::new();
        for change in changes {
            let span = MultiBufferOffset(change.range.start)..MultiBufferOffset(change.range.end);
            for fold in display.folds_in_range(span.clone()) {
                let start = fold.range.start.to_point(buffer);
                let end = fold.range.end.to_point(buffer);
                // Only refold creases that travel intact with one of the two
                // units. A fold spanning their boundary cannot be preserved.
                let Some(moved) = std::iter::once(&change.source)
                    .chain(change.neighbor.as_ref())
                    .find_map(|placement| Some(placement.map(start)?..placement.map(end)?))
                else {
                    return;
                };
                refold.push((start..end, moved, fold.placeholder.clone()));
            }
            unfold.push(span.clone());
            edits.push((span, change.replacement));
        }
        self.finalize_last_transaction(cx);
        self.transact(window, cx, |editor, window, cx| {
            editor.unfold_ranges(&unfold, false, false, cx);
            editor.edit(edits, cx);
            let after = editor.buffer.read(cx).snapshot(cx);
            // Indentation can differ on every line of a moved block. Map
            // columns against the actual edit, not just its first line.
            let restore = |before: Point, mut point: Point, bias| {
                if point.column > 0 && point.row <= after.max_point().row {
                    let old = snapshot.indent_size_for_line(before.row).len;
                    let new = after
                        .indent_size_for_line(multi_buffer::MultiBufferRow(point.row))
                        .len;
                    point.column = if point.column >= old {
                        point.column.saturating_sub(old).saturating_add(new)
                    } else {
                        point.column.min(new)
                    };
                }
                after.clip_point(point, bias)
            };
            for (selection, previous) in selections.iter_mut().zip(original) {
                selection.start = restore(previous.start, selection.start, Bias::Left);
                selection.end = restore(previous.end, selection.end, Bias::Right);
            }
            let creases = refold
                .into_iter()
                .map(|(previous, moved, placeholder)| {
                    let start = restore(previous.start, moved.start, Bias::Left);
                    let end = restore(previous.end, moved.end, Bias::Right);
                    Crease::simple(start..end, placeholder)
                })
                .collect();
            editor.fold_creases(creases, false, window, cx);
            editor.change_selections(
                SelectionEffects::scroll(Autoscroll::fit()),
                window,
                cx,
                |current| {
                    current.select(selections);
                },
            );
        });
        self.finalize_last_transaction(cx);
    }
}

struct Change {
    range: Range<usize>,
    replacement: String,
    source: Placement,
    neighbor: Option<Placement>,
    added_rows: u32,
}

struct Placement {
    rows: Range<u32>,
    start: u32,
}

impl Placement {
    fn map(&self, mut point: Point) -> Option<Point> {
        if !self.rows.contains(&point.row) {
            return None;
        }
        point.row = self.start.checked_add(point.row - self.rows.start)?;
        Some(point)
    }

    fn relocate(&self, selection: &mut Selection<Point>) -> Option<()> {
        selection.start = self.map(selection.start)?;
        selection.end = if selection.end == Point::new(self.rows.end, 0) {
            Point::new(self.start.checked_add(self.rows.end - self.rows.start)?, 0)
        } else {
            self.map(selection.end)?
        };
        Some(())
    }
}

fn line_start(buffer: &BufferSnapshot, row: u32) -> usize {
    buffer.point_to_offset(Point::new(row, 0))
}

fn line_end(buffer: &BufferSnapshot, row: u32) -> usize {
    line_start(buffer, row) + buffer.line_len(row) as usize
}

fn rows_range(buffer: &BufferSnapshot, rows: &Range<u32>) -> Range<usize> {
    line_start(buffer, rows.start)..line_end(buffer, rows.end - 1)
}

fn text(buffer: &BufferSnapshot, range: Range<usize>) -> String {
    buffer.text_for_range(range).collect()
}

fn indentation(buffer: &BufferSnapshot, row: u32) -> String {
    buffer
        .chars_at(line_start(buffer, row))
        .take_while(|ch| matches!(ch, ' ' | '\t'))
        .collect()
}
