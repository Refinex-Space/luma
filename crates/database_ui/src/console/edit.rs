mod model;
#[cfg(test)]
mod tests;

use super::*;
use database_core::{EditBatch, EditRollback};
use model::{Row, Rows};
use std::collections::VecDeque;
use ui::t;
use uuid::Uuid;

pub(super) struct Draft {
    page: Arc<Page>,
    row: usize,
    column: usize,
    value: Entity<Editor>,
    null: bool,
    expanded: bool,
    _subscription: gpui::Subscription,
}

enum Preview {
    Paste(Option<Rows>),
    Changes(EditBatch),
    Reload {
        fresh: Arc<Page>,
        corrected: Option<Rows>,
    },
}

struct Panel {
    preview: Preview,
    editor: Entity<Editor>,
}

#[derive(Default)]
pub(super) struct Pending {
    page: Option<Arc<Page>>,
    rows: Rows,
    undo: VecDeque<Rows>,
    redo: Vec<Rows>,
    panel: Option<Panel>,
    submitting: Option<Uuid>,
    unknown: Option<Uuid>,
    // A successful write cannot become a draft again when the follow-up read fails.
    committed: Option<Uuid>,
    conflict: Option<usize>,
}

impl Pending {
    pub(super) fn unknown_id(&self) -> Option<Uuid> {
        self.unknown
    }

    pub(super) fn panel_open(&self) -> bool {
        self.panel.is_some()
    }
    pub(super) fn busy(&self) -> bool {
        self.submitting.is_some()
    }

    fn current(&self, page: &Arc<Page>) -> bool {
        self.page
            .as_ref()
            .is_some_and(|original| Arc::ptr_eq(page, original))
    }

    fn replace(&mut self, page: Arc<Page>, rows: Rows) -> anyhow::Result<()> {
        rows.validate_size()?;
        if !self.current(&page) {
            anyhow::ensure!(
                self.rows.0.is_empty(),
                "Row changed. Refresh before editing again."
            );
            *self = Self {
                page: Some(page),
                ..Self::default()
            };
        }
        if self.rows != rows {
            self.undo.push_back(std::mem::replace(&mut self.rows, rows));
            // Rows and strings are shared across snapshots. Keep even repeated
            // full-page pastes bounded without copying the original result.
            if self.undo.len() > 32 {
                self.undo.pop_front();
            }
            self.redo.clear();
        }
        self.conflict = None;
        self.panel = None;
        Ok(())
    }
}

fn original_row(page: &Page, row: usize) -> Option<Vec<(String, Option<String>)>> {
    let cells = page.rows.get(row)?;
    if !page.editable || page.truncated || cells.is_empty() || cells.len() != page.columns.len() {
        return None;
    }
    Some(
        page.columns
            .iter()
            .cloned()
            .zip(cells.iter().cloned())
            .collect(),
    )
}

fn value_editor(
    text: String,
    read_only: bool,
    window: &mut Window,
    cx: &mut App,
) -> Entity<Editor> {
    let buffer = cx.new(|cx| Buffer::local(text, cx));
    cx.new(|cx| {
        let mut editor = Editor::for_buffer(buffer, None, window, cx);
        editor.set_read_only(read_only);
        editor.set_show_edit_predictions(Some(false), window, cx);
        editor.set_minimap_visibility(MinimapVisibility::Disabled, window, cx);
        editor.set_show_gutter(false, cx);
        editor.set_soft_wrap();
        editor
    })
}

impl Console {
    pub(super) fn has_drafts(&self) -> bool {
        self.edit.is_some()
            || !self.pending.rows.0.is_empty()
            || self.pending.panel.is_some()
            || self.pending.unknown.is_some()
            || self.pending.busy()
    }

    fn local_page(&self) -> Option<&Arc<Page>> {
        self.page.as_ref().filter(|page| self.pending.current(page))
    }

    pub(super) fn read_only_reason(&self, page: &Page) -> Option<&'static str> {
        if !self.source.engine.is_sql()
            || !matches!(self.operation, Operation::Browse { .. })
            || self.can_edit()
            || self.has_drafts()
            || self.exporting.is_some()
            || self.execution.manual()
        {
            return None;
        }
        Some(
            if self.source.production || self.source.read_only || self.snapshot {
                t("This data source is read-only")
            } else if page.truncated {
                t("Clipped values cannot be used to verify edits.")
            } else if self.pending.committed.is_some() && self.pending.committed == page.result_id {
                t("Changes committed. Refresh the page before editing again.")
            } else if let Some(reason) = page.edit_blocked {
                t(reason)
            } else {
                t(
                    "Grid editing requires a base table with a primary key, supported columns and verifiable original values.",
                )
            },
        )
    }

    pub(super) fn can_edit(&self) -> bool {
        !self.snapshot
            && self.binding.is_some()
            && self.source.engine.is_sql()
            && self.exporting.is_none()
            && !self.execution.manual()
            && !self.source.read_only
            && !self.source.production
            && self.pending.unknown.is_none()
            && !self.pending.busy()
            && self.pending.panel.is_none()
            && matches!(self.operation, Operation::Browse { .. })
            && self.page.as_ref().is_some_and(|page| {
                (page.editable || page.rows.is_empty() && page.can_insert())
                    && !page.truncated
                    && page.edit_schema.is_some()
                    && page.table_origin.is_some()
                    && page.result_id.is_some()
                    && page.result_id != self.pending.committed
                    && (self.pending.rows.0.is_empty() || self.pending.current(page))
            })
    }

    fn editable_page(&mut self, cx: &mut Context<Self>) -> Option<Arc<Page>> {
        if !self.can_edit()
            || self.running.is_some()
            || self.stale_result(cx)
            || !self.check_target(cx)
        {
            return None;
        }
        self.page.clone()
    }

    fn edit_row(&self) -> Option<usize> {
        match self.selection? {
            Selection::Row(row) => Some(row),
            selection => selection.head().map(|(row, _)| row),
        }
    }

    pub(super) fn grid_row_count(&self, page: &Page) -> usize {
        if self.local_page().is_some() {
            self.pending.rows.count(page)
        } else {
            page.rows.len()
        }
    }

    pub(super) fn draft_value<'a>(
        &'a self,
        row: usize,
        column: usize,
        original: Option<&'a str>,
    ) -> Option<&'a str> {
        let Some(page) = self.local_page() else {
            return original;
        };
        if let Some(value) = self
            .pending
            .rows
            .0
            .get(&row)
            .and_then(|change| change.cells.get(&column))
        {
            value.as_deref()
        } else if row >= page.rows.len() {
            Some(
                if page
                    .edit_schema
                    .as_deref()
                    .is_some_and(|schema| schema.can_omit(column))
                {
                    "DEFAULT"
                } else {
                    t("Required")
                },
            )
        } else {
            original
        }
    }

    pub(super) fn draft_marker(&self, row: usize, column: Option<usize>) -> Option<&'static str> {
        let page = self.local_page()?;
        let change = self.pending.rows.0.get(&row)?;
        if self.pending.conflict == Some(row) && column.is_none() {
            return Some("! ");
        }
        if change.deleted {
            return Some("− ");
        }
        if row >= page.rows.len() {
            return Some("+ ");
        }
        column
            .is_none_or(|column| change.cells.contains_key(&column))
            .then_some("* ")
    }

    pub(super) fn inline_editor(&self, row: usize, column: usize) -> Option<AnyElement> {
        let edit = self.edit.as_ref()?;
        (edit.row == row && edit.column == column && !edit.expanded).then(|| {
            div()
                .size_full()
                .key_context("DatabaseGridEdit")
                .child(edit.value.clone())
                .into_any_element()
        })
    }

    pub(super) fn edit_cell(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.edit.is_some() {
            return;
        }
        let (Some(page), Some((row, column))) = (
            self.editable_page(cx),
            self.selection.and_then(Selection::head),
        ) else {
            return;
        };
        if column >= page.columns.len()
            || row >= self.grid_row_count(&page)
            || row < page.rows.len() && original_row(&page, row).is_none()
        {
            return;
        }
        let change = self.pending.rows.0.get(&row);
        if change.is_some_and(|change| change.deleted) {
            self.error = Some(t("Restore this row before editing.").into());
            cx.notify();
            return;
        }
        let cell = change
            .and_then(|change| change.cells.get(&column))
            .map(|value| value.as_deref())
            .or_else(|| {
                page.rows
                    .get(row)?
                    .get(column)
                    .map(|value| value.as_deref())
            });
        let text = cell.flatten().unwrap_or_default().to_owned();
        let null = cell == Some(None);
        let expanded = text.contains(['\n', '\r']) || text.len() > 256;
        let value = if expanded {
            value_editor(text, false, window, cx)
        } else {
            // A full editor wraps the suffix below the fixed row height and
            // shows a vertical scrollbar even for short, single-line values.
            cx.new(|cx| {
                let mut editor = Editor::single_line(window, cx);
                editor.set_show_edit_predictions(Some(false), window, cx);
                editor.set_text(text, window, cx);
                editor
            })
        };
        if null {
            value.update(cx, |value, cx| {
                value.set_placeholder_text("NULL", window, cx)
            });
        }
        let subscription = cx.subscribe_in(&value, window, |view, value, event, window, cx| {
            if !matches!(event, editor::EditorEvent::BufferEdited) {
                return;
            }
            let Some(draft) = view.edit.as_mut().filter(|draft| &draft.value == value) else {
                return;
            };
            if draft.null {
                draft.null = false;
                value.update(cx, |value, cx| value.set_placeholder_text("", window, cx));
            }
            if !draft.expanded
                && value.read(cx).buffer().read(cx).len(cx).0 <= MAX_CELL
                && value.read(cx).text(cx).contains('\n')
            {
                draft.expanded = true;
                value.update(cx, |editor, _| editor.set_mode(editor::EditorMode::full()));
            }
            cx.notify();
        });
        value.focus_handle(cx).focus(window, cx);
        self.detail = None;
        self.finder = None;
        self.error = None;
        self.reveal_cell(row, column, window, cx);
        self.selection = Some(Selection::Cell(row, column));
        self.edit = Some(Draft {
            page,
            row,
            column,
            value,
            null,
            expanded,
            _subscription: subscription,
        });
        cx.emit(());
        cx.notify();
    }

    pub(super) fn submit_edit(
        &mut self,
        delete: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.edit.is_some() == delete {
            return;
        }
        let Some(page) = self.editable_page(cx) else {
            return;
        };
        let mut next = self.pending.rows.clone();
        if delete {
            let Some(row) = self.edit_row() else {
                return;
            };
            let (first, last) = match self.selection {
                Some(Selection::Rect { anchor, head }) => {
                    (anchor.0.min(head.0), anchor.0.max(head.0))
                }
                _ => (row, row),
            };
            if last >= next.count(&page) || last - first >= MAX_ROWS {
                return;
            }
            for row in (first..=last).rev() {
                next.toggle_delete(&page, row);
            }
        } else if let Some(edit) = &self.edit {
            if !Arc::ptr_eq(&page, &edit.page)
                || self.selection != Some(Selection::Cell(edit.row, edit.column))
            {
                self.error = Some(t("Row changed. Refresh before editing again.").into());
                cx.notify();
                return;
            }
            if !edit.null && edit.value.read(cx).buffer().read(cx).len(cx).0 > MAX_CELL {
                self.error = Some(t("Request exceeds the 16 KiB limit").into());
                cx.notify();
                return;
            }
            let value = (!edit.null).then(|| Arc::<str>::from(edit.value.read(cx).text(cx)));
            if !page
                .edit_schema
                .as_ref()
                .is_some_and(|schema| schema.accepts(edit.column, value.as_deref()))
            {
                self.error = Some(t("Invalid value for this column or key.").into());
                cx.notify();
                return;
            }
            if edit.row >= page.rows.len()
                && page
                    .edit_schema
                    .as_ref()
                    .is_some_and(|schema| !schema.accepts_insert(edit.column, value.as_deref()))
            {
                self.error =
                    Some(t("Use DEFAULT instead of zero for an auto-increment column.").into());
                cx.notify();
                return;
            }
            next.assign(&page, edit.row, edit.column, value);
        }
        self.stage_rows(page, next, window, cx);
    }

    fn stage_rows(
        &mut self,
        page: Arc<Page>,
        next: Rows,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if let Err(error) = self.pending.replace(page.clone(), next) {
            self.error = Some(t(&error.to_string()).to_owned().into());
            cx.notify();
            return false;
        }
        self.error = None;
        self.edit = None;
        if self
            .edit_row()
            .is_some_and(|row| row >= self.pending.rows.count(&page))
        {
            self.selection = None;
        }
        self.interaction
            .read(cx)
            .focus_handle
            .clone()
            .focus(window, cx);
        cx.emit(());
        cx.notify();
        true
    }

    pub(super) fn add_row(&mut self, duplicate: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.edit.is_some() {
            return;
        }
        let Some(page) = self.editable_page(cx) else {
            return;
        };
        let Some(schema) = page.edit_schema.as_deref() else {
            return;
        };
        let mut next = self.pending.rows.clone();
        let row = next.count(&page);
        let mut entry = Row::default();
        if duplicate {
            let Some(original) = self.edit_row().filter(|index| *index < row) else {
                return;
            };
            let pending = next.0.get(&original);
            if pending.is_some_and(|change| change.deleted) {
                return;
            }
            for index in 0..page.columns.len() {
                // Never inherit an existing identity, including a composite key.
                if schema.primary(index) {
                    continue;
                }
                if let Some(value) = pending.and_then(|change| change.cells.get(&index)) {
                    entry.cells.insert(index, value.clone());
                } else if let Some(value) = page.rows.get(original).and_then(|row| row.get(index)) {
                    entry.cells.insert(index, value.as_deref().map(Arc::from));
                }
            }
        }
        let column = (0..page.columns.len())
            .find(|index| !schema.can_omit(*index) && !entry.cells.contains_key(index))
            .or_else(|| {
                self.visible_columns()
                    .into_iter()
                    .find(|index| !schema.primary(*index))
            })
            .unwrap_or_default();
        next.0.insert(row, Arc::new(entry));
        if self.stage_rows(page, next, window, cx) {
            self.select(Selection::Cell(row, column), false, window, cx);
            self.reveal_cell(row, column, window, cx);
        }
    }

    fn restore_row(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (Some(page), Some(row)) = (self.local_page().cloned(), self.edit_row()) else {
            return;
        };
        if self.pending.unknown.is_some() || self.running.is_some() {
            return;
        }
        let mut next = self.pending.rows.clone();
        next.remove(&page, row);
        self.stage_rows(page, next, window, cx);
    }

    pub(super) fn undo_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.move_edit(false, window, cx);
    }

    fn move_edit(&mut self, redo: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.local_page().is_none()
            || self.edit.is_some()
            || self.running.is_some()
            || self.pending.unknown.is_some()
            || self.pending.panel.is_some()
        {
            return;
        }
        if redo {
            if let Some(next) = self.pending.redo.pop() {
                self.pending
                    .undo
                    .push_back(std::mem::replace(&mut self.pending.rows, next));
            }
        } else if let Some(previous) = self.pending.undo.pop_back() {
            self.pending
                .redo
                .push(std::mem::replace(&mut self.pending.rows, previous));
        }
        self.pending.conflict = None;
        self.error = None;
        if self.page.as_ref().is_some_and(|page| {
            self.edit_row()
                .is_some_and(|row| row >= self.grid_row_count(page))
        }) {
            self.selection = None;
        }
        self.interaction
            .read(cx)
            .focus_handle
            .clone()
            .focus(window, cx);
        cx.emit(());
        cx.notify();
    }

    pub(super) fn cancel_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.pending.busy() {
            return;
        }
        self.edit = None;
        self.pending.panel = None;
        self.error = None;
        self.interaction
            .read(cx)
            .focus_handle
            .clone()
            .focus(window, cx);
        cx.emit(());
        cx.notify();
    }

    pub(super) fn discard_edits(&mut self, cx: &mut Context<Self>) {
        if self.pending.busy() || self.pending.unknown.is_some() {
            return;
        }
        self.pending = Pending {
            committed: self.pending.committed,
            ..Default::default()
        };
        self.edit = None;
        self.error = None;
        cx.emit(());
        cx.notify();
    }

    pub(super) fn stop_edit(&mut self, cx: &mut Context<Self>) -> bool {
        if self.pending.busy() {
            self.error=Some(t("The submission is still running. Wait for its outcome before making another change.").into());
            cx.notify();
            true
        } else {
            false
        }
    }

    fn prepare_preview(
        &mut self,
        page: Arc<Page>,
        task: Task<anyhow::Result<(Preview, String)>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.error = None;
        self.detail = None;
        self.finder = None;
        self.running = Some(cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            this.update_in(cx, |this, window, cx| {
                this.running = None;
                if !this
                    .page
                    .as_ref()
                    .is_some_and(|current| Arc::ptr_eq(current, &page))
                    || !this.check_target(cx)
                {
                    cx.notify();
                    return;
                }
                match result {
                    Ok((preview, text)) => {
                        let editor = value_editor(text, true, window, cx);
                        if this
                            .interaction
                            .read(cx)
                            .focus_handle
                            .contains_focused(window, cx)
                            || this.editor.focus_handle(cx).contains_focused(window, cx)
                        {
                            editor.focus_handle(cx).focus(window, cx);
                        }
                        if !this.pending.current(&page) {
                            this.pending = Pending::default();
                        }
                        this.pending.page = Some(page);
                        this.pending.panel = Some(Panel { preview, editor });
                        cx.emit(());
                    }
                    Err(error) => this.error = Some(t(&error.to_string()).to_owned().into()),
                }
                cx.notify();
            })
            .log_err();
        }));
        cx.notify();
    }

    pub(super) fn paste_cells(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.edit.is_some() {
            return;
        }
        let Some(page) = self.editable_page(cx) else {
            return;
        };
        let Some(text) = cx
            .read_from_clipboard()
            .and_then(|item| grid::paste_text(&item))
        else {
            return;
        };
        let columns = self.visible_columns();
        let Some(&first) = columns.first() else {
            return;
        };
        let (row, column) = self
            .selected_area()
            .and_then(|area| Some((area.rows.start, *area.columns.first()?)))
            .or_else(|| self.selection.and_then(Selection::head))
            .unwrap_or((self.edit_row().unwrap_or_default(), first));
        let rows = self.pending.rows.clone();
        let first_row = self.grid_row_number(0);
        let task = cx.background_spawn({
            let page = page.clone();
            async move {
                let (changes, text) =
                    model::paste(&page, rows, row, first_row, &columns, column, &text)?;
                Ok((Preview::Paste(changes), text))
            }
        });
        self.prepare_preview(page, task, window, cx);
    }

    pub(super) fn review_edits(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.edit.is_some() || self.pending.rows.0.is_empty() {
            return;
        }
        let Some(page) = self.editable_page(cx) else {
            return;
        };
        let rows = self.pending.rows.clone();
        let first_row = self.grid_row_number(0);
        let task = cx.background_spawn({
            let page = page.clone();
            async move {
                let (batch, text) = rows.preview(page, first_row)?;
                Ok((Preview::Changes(batch), text))
            }
        });
        self.prepare_preview(page, task, window, cx);
    }

    fn reload_edits(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.edit.is_some()
            || self.pending.panel_open()
            || self.running.is_some()
            || !self.check_target(cx)
        {
            return;
        }
        let Some(page) = self.local_page().cloned() else {
            return;
        };
        let Some(view) = page.table_view.clone() else {
            return;
        };
        let rows = self.pending.rows.clone();
        let unknown = self.pending.unknown.is_some();
        let request = self.read_table(self.operation.clone(), view, window, cx);
        let task = cx.spawn({
            let page = page.clone();
            async move |_, cx| {
                let fresh = Arc::new(request.await?);
                cx.background_spawn(async move {
                    let (corrected, text) = rows.compare(&page, &fresh, unknown)?;
                    Ok((Preview::Reload { fresh, corrected }, text))
                })
                .await
            }
        });
        self.prepare_preview(page, task, window, cx);
    }

    fn accept_preview(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.running.is_some()
            || !self.check_target(cx)
            || self.stale_result(cx)
            || self.pending.busy()
        {
            return;
        }
        let Some(page) = self.local_page().cloned() else {
            return;
        };
        let Some(panel) = self.pending.panel.take() else {
            return;
        };
        match panel.preview {
            Preview::Paste(Some(rows)) if self.pending.unknown.is_none() => {
                self.stage_rows(page, rows, window, cx);
            }
            Preview::Changes(batch)
                if self.can_edit()
                    && matches!(&self.operation,Operation::Browse{object,..} if object==batch.object()) =>
            {
                self.submit_batch(batch, page, window, cx);
            }
            Preview::Reload { fresh, corrected }
                if corrected.is_some() || self.pending.unknown.is_some() =>
            {
                self.pending = Pending {
                    page: Some(fresh.clone()),
                    rows: corrected.unwrap_or_default(),
                    ..Default::default()
                };
                self.page = Some(fresh);
                self.selection = None;
                self.prepare_columns(cx);
                self.cancel_edit(window, cx);
            }
            _ => self.cancel_edit(window, cx),
        }
    }

    fn submit_batch(
        &mut self,
        batch: EditBatch,
        page: Arc<Page>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.pending.submitting = Some(batch.id());
        self.pending.conflict = None;
        self.error = None;
        let task = DatabasePanel::run(
            self.panel.clone(),
            self.source.clone(),
            Operation::EditBatch(Box::new(batch.clone())),
            window,
            cx,
        );
        self.running = Some(cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            this.update_in(cx, |this, window, cx| {
                if this.pending.submitting != Some(batch.id()) {
                    return;
                }
                this.running = None;
                this.pending.submitting = None;
                if !this.pending.current(&page) || this.local_page().is_none() {
                    this.pending.unknown = Some(batch.id());
                } else {
                    this.finish_batch(batch, result, window, cx);
                }
                cx.emit(());
                cx.notify();
            })
            .log_err();
        }));
        cx.notify();
    }

    fn finish_batch(
        &mut self,
        batch: EditBatch,
        result: anyhow::Result<Page>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match result {
            Ok(result)
                if result.result_id == Some(batch.id())
                    && result.affected == batch.len() as u64 =>
            {
                self.pending = Pending {
                    committed: self.page.as_ref().and_then(|page| page.result_id),
                    ..Default::default()
                };
                self.selection = None;
                self.error = None;
                self.refresh_rows(window, cx);
            }
            Err(error) if error.is::<EditRollback>() => {
                let position = error
                    .downcast_ref::<EditRollback>()
                    .and_then(|rollback| rollback.change);
                self.pending.conflict =
                    position.and_then(|index| self.pending.rows.0.keys().nth(index).copied());
                self.error = Some(if let Some(row) = self.pending.conflict {
                    let column = self
                        .pending
                        .rows
                        .0
                        .get(&row)
                        .and_then(|change| change.cells.keys().next().copied())
                        .unwrap_or_default();
                    self.selection = Some(Selection::Cell(row, column));
                    self.reveal_cell(row, column, window, cx);
                    format!("#{} · {}", self.grid_row_number(row), t("Change rejected. All changes rolled back. Correct the draft or compare live values.")).into()
                } else {
                    t("Table definition changed. All changes rolled back.").into()
                });
            }
            Err(error) if !batch.dispatched() => {
                self.error = Some(t(&error.to_string()).to_owned().into());
            }
            _ => {
                self.pending.unknown = Some(batch.id());
                self.error = Some(
                    format!(
                        "{} · {}",
                        t("Write outcome unknown. Reload and verify before editing."),
                        batch.id()
                    )
                    .into(),
                );
            }
        }
        self.interaction
            .read(cx)
            .focus_handle
            .clone()
            .focus(window, cx);
    }

    fn confirm_discard(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.running.is_some() || self.pending.unknown.is_some() {
            return;
        }
        let Some(page) = self.local_page().cloned() else {
            return;
        };
        let answer = window.prompt(
            gpui::PromptLevel::Warning,
            t("Discard all grid changes?"),
            Some(t("This removes the local drafts and their undo history.")),
            &[t("Cancel"), t("Discard")],
            cx,
        );
        self.running = Some(cx.spawn_in(window, async move |this, cx| {
            let discard = answer.await == Ok(1);
            this.update_in(cx, |this, window, cx| {
                this.running = None;
                if discard && this.pending.current(&page) {
                    this.discard_edits(cx);
                }
                this.interaction
                    .read(cx)
                    .focus_handle
                    .clone()
                    .focus(window, cx);
                cx.notify();
            })
            .log_err();
        }));
    }

    pub(super) fn edit_tools(&self, cx: &Context<Self>) -> Option<AnyElement> {
        if !self.can_edit()
            || self.detail.is_some()
            || !self.target_active(cx)
            || self.stale_result(cx)
        {
            return None;
        }
        let busy = self.running.is_some();
        let row = self.edit_row();
        let deleted = row
            .and_then(|row| self.pending.rows.0.get(&row))
            .is_some_and(|change| change.deleted);
        Some(
            h_flex()
                .gap_0p5()
                .flex_none()
                .child(
                    tool("edit-cell", IconName::Pencil, t("Edit cell"))
                        .tooltip(Tooltip::for_action_title(t("Edit cell"), &EditCell))
                        .disabled(
                            busy || self.selection.and_then(Selection::head).is_none() || deleted,
                        )
                        .on_click(cx.listener(|this, _, window, cx| this.edit_cell(window, cx))),
                )
                .child(
                    tool("add-row", IconName::Plus, t("Add row"))
                        .tooltip(Tooltip::for_action_title(t("Add row"), &AddRow))
                        .disabled(busy)
                        .on_click(
                            cx.listener(|this, _, window, cx| this.add_row(false, window, cx)),
                        ),
                )
                .child(
                    tool("duplicate-row", IconName::Copy, t("Duplicate row"))
                        .tooltip(Tooltip::for_action_title(t("Duplicate row"), &DuplicateRow))
                        .disabled(busy || row.is_none() || deleted)
                        .on_click(
                            cx.listener(|this, _, window, cx| this.add_row(true, window, cx)),
                        ),
                )
                .child(
                    tool("paste-grid", IconName::Paste, t("Preview paste"))
                        .tooltip(Tooltip::for_action_title(
                            t("Preview paste"),
                            &editor::actions::Paste,
                        ))
                        .disabled(busy || deleted)
                        .on_click(cx.listener(|this, _, window, cx| this.paste_cells(window, cx))),
                )
                .child(
                    tool(
                        "delete-row",
                        if deleted {
                            IconName::Undo
                        } else {
                            IconName::Trash
                        },
                        if deleted {
                            t("Restore row")
                        } else {
                            t("Mark for deletion")
                        },
                    )
                    .tooltip(Tooltip::for_action_title(
                        if deleted {
                            t("Restore row")
                        } else {
                            t("Mark for deletion")
                        },
                        &DeleteRow,
                    ))
                    .hover_color(Color::Error)
                    .disabled(busy || row.is_none())
                    .on_click(
                        cx.listener(|this, _, window, cx| this.submit_edit(true, window, cx)),
                    ),
                )
                .into_any_element(),
        )
    }

    pub(super) fn edit_bar(&self, draft: &Draft, cx: &Context<Self>) -> impl IntoElement {
        let name = draft
            .page
            .columns
            .get(draft.column)
            .cloned()
            .unwrap_or_default();
        let schema = draft.page.edit_schema.as_deref();
        let kind = schema
            .and_then(|schema| schema.column_type(draft.column))
            .unwrap_or_default();
        let nullable = schema.is_some_and(|schema| schema.accepts(draft.column, None));
        let insert = draft.row >= draft.page.rows.len();
        let can_default = insert && schema.is_some_and(|schema| schema.can_omit(draft.column));
        let old = draft
            .page
            .rows
            .get(draft.row)
            .and_then(|cells| cells.get(draft.column));
        let old = match old {
            None => "DEFAULT".to_string(),
            Some(None) => "NULL".to_string(),
            Some(Some(value)) => format!("{:?}", value.chars().take(128).collect::<String>()),
        };
        h_flex()
            .w_full()
            .flex_none()
            .py_1()
            .px_2()
            .gap_2()
            .border_y_1()
            .border_color(cx.theme().colors().border)
            .child(
                Icon::new(IconName::Pencil)
                    .size(IconSize::Small)
                    .color(Color::Muted),
            )
            .child(
                Label::new(format!(
                    "#{} · {name} · {kind}   {old}",
                    self.grid_row_number(draft.row)
                ))
                .buffer_font(cx)
                .truncate()
                .flex_1(),
            )
            .child(
                tool(
                    "expand-grid-editor",
                    IconName::ExpandVertical,
                    t("Toggle multiline editor"),
                )
                .disabled(draft.null)
                .on_click(cx.listener(|this, _, window, cx| {
                    if let Some(edit) = &mut this.edit {
                        edit.expanded = !edit.expanded;
                        edit.value.update(cx, |editor, _| {
                            editor.set_mode(if edit.expanded {
                                editor::EditorMode::full()
                            } else {
                                editor::EditorMode::SingleLine
                            });
                        });
                        edit.value.focus_handle(cx).focus(window, cx);
                        cx.notify();
                    }
                })),
            )
            .when(can_default, |bar| {
                bar.child(Button::new("use-default", "DEFAULT").on_click(cx.listener(
                    |this, _, window, cx| {
                        if let Some(edit) = &this.edit {
                            let mut rows = this.pending.rows.clone();
                            if let Some(row) = rows.0.get_mut(&edit.row) {
                                Arc::make_mut(row).cells.remove(&edit.column);
                            }
                            this.stage_rows(edit.page.clone(), rows, window, cx);
                        }
                    },
                )))
            })
            .child(
                ui::Checkbox::new("make-null", draft.null.into())
                    .label("NULL")
                    .disabled(!nullable)
                    .on_click(cx.listener(|this, _, window, cx| {
                        if let Some(edit) = &mut this.edit {
                            edit.null = !edit.null;
                            edit.value.update(cx, |value, cx| {
                                value.set_placeholder_text(
                                    if edit.null { "NULL" } else { "" },
                                    window,
                                    cx,
                                )
                            });
                            edit.value.focus_handle(cx).focus(window, cx);
                            cx.notify();
                        }
                    })),
            )
            .child(
                Button::new("cancel-change", t("Cancel"))
                    .on_click(cx.listener(|this, _, window, cx| this.cancel_edit(window, cx))),
            )
            .child(
                Button::new("stage-change", t("Keep in draft"))
                    .style(ButtonStyle::Filled)
                    .on_click(
                        cx.listener(|this, _, window, cx| this.submit_edit(false, window, cx)),
                    ),
            )
    }

    pub(super) fn edit_body(&self, draft: &Draft, cx: &App) -> AnyElement {
        if !draft.expanded {
            return div().into_any_element();
        }
        div()
            .w_full()
            .key_context("DatabaseGridEdit")
            .h(rems(7.))
            .min_h(rems(2.25))
            .max_h(relative(0.5))
            .overflow_hidden()
            .border_1()
            .border_color(cx.theme().colors().border_focused)
            .p_2()
            .child(draft.value.clone())
            .into_any_element()
    }

    pub(super) fn pending_bar(&self, cx: &Context<Self>) -> Option<AnyElement> {
        if self.edit.is_some()
            || self.pending.panel_open()
            || self.local_page().is_none()
            || self.pending.rows.0.is_empty() && self.pending.redo.is_empty()
        {
            return None;
        }
        let busy = self.running.is_some();
        let uncertain = self.pending.unknown.is_some();
        let changes = !self.pending.rows.0.is_empty();
        let summary = if let Some(id) = self.pending.unknown {
            format!("{} · {id}", t("Write outcome unknown"))
        } else if self.pending.busy() {
            t("Submitting grid changes…").to_owned()
        } else {
            format!("{} · {}", t("Local changes"), self.pending.rows.0.len())
        };
        Some(
            h_flex()
                .w_full()
                .flex_none()
                .px_2()
                .py_1()
                .gap_1()
                .border_b_1()
                .border_color(cx.theme().colors().border)
                .child(Label::new(summary).truncate().flex_1().color(if uncertain {
                    Color::Error
                } else {
                    Color::Warning
                }))
                .when(!uncertain, |bar| {
                    bar.child(
                        tool("undo-grid", IconName::Undo, t("Undo grid change"))
                            .tooltip(Tooltip::for_action_title(
                                t("Undo grid change"),
                                &UndoGridChange,
                            ))
                            .disabled(busy || self.pending.undo.is_empty())
                            .on_click(
                                cx.listener(|this, _, window, cx| this.undo_edit(window, cx)),
                            ),
                    )
                    .child(
                        tool("redo-grid", IconName::Redo, t("Redo grid change"))
                            .disabled(busy || self.pending.redo.is_empty())
                            .on_click(
                                cx.listener(|this, _, window, cx| this.move_edit(true, window, cx)),
                            ),
                    )
                    .child(
                        tool("restore-grid-row", IconName::RotateCcw, t("Revert row"))
                            .disabled(
                                busy || !self
                                    .edit_row()
                                    .is_some_and(|row| self.pending.rows.0.contains_key(&row)),
                            )
                            .on_click(
                                cx.listener(|this, _, window, cx| this.restore_row(window, cx)),
                            ),
                    )
                    .child(
                        Button::new("discard-grid", t("Discard"))
                            .disabled(busy)
                            .on_click(
                                cx.listener(|this, _, window, cx| this.confirm_discard(window, cx)),
                            ),
                    )
                })
                .child(
                    Button::new("compare-grid", t("Reload and compare"))
                        .disabled(busy || !changes || !self.target_active(cx))
                        .on_click(cx.listener(|this, _, window, cx| this.reload_edits(window, cx))),
                )
                .when(!uncertain, |bar| {
                    bar.child(
                        Button::new("review-grid", t("Review changes…"))
                            .style(ButtonStyle::Filled)
                            .tooltip(Tooltip::for_action_title(
                                t("Review changes…"),
                                &ReviewGridChanges,
                            ))
                            .disabled(
                                busy || !changes || !self.can_edit() || !self.target_active(cx),
                            )
                            .on_click(
                                cx.listener(|this, _, window, cx| this.review_edits(window, cx)),
                            ),
                    )
                })
                .into_any_element(),
        )
    }

    pub(super) fn pending_panel(&self, cx: &Context<Self>) -> Option<AnyElement> {
        let panel = self.pending.panel.as_ref()?;
        let (title, action, disabled) = match &panel.preview {
            Preview::Changes(batch) => (
                format!(
                    "{} · {} · {}",
                    t("Grid changes"),
                    batch.object(),
                    batch.len()
                ),
                t("Submit…"),
                false,
            ),
            Preview::Paste(rows) => (
                t("Paste mapping").to_owned(),
                t("Keep in draft"),
                rows.is_none(),
            ),
            Preview::Reload { corrected, .. } => (
                t("Original → live · draft").to_owned(),
                if self.pending.unknown.is_some() {
                    t("Verified · clear draft")
                } else {
                    t("Use live originals")
                },
                corrected.is_none() && self.pending.unknown.is_none(),
            ),
        };
        Some(
            v_flex()
                .key_context("DatabaseGridReview")
                .flex_1()
                .min_h_0()
                .w_full()
                .overflow_hidden()
                .on_action(
                    cx.listener(|this, _: &menu::Cancel, window, cx| this.cancel_edit(window, cx)),
                )
                .child(
                    h_flex()
                        .w_full()
                        .flex_none()
                        .px_2()
                        .py_1()
                        .gap_2()
                        .border_b_1()
                        .border_color(cx.theme().colors().border)
                        .child(Label::new(title).truncate().color(Color::Accent))
                        .child(
                            Label::new(self.target())
                                .size(LabelSize::Small)
                                .color(Color::Muted)
                                .truncate_middle()
                                .flex_1(),
                        )
                        .child(Button::new("cancel-preview", t("Back")).on_click(
                            cx.listener(|this, _, window, cx| this.cancel_edit(window, cx)),
                        ))
                        .child(
                            Button::new("accept-preview", action)
                                .style(ButtonStyle::Filled)
                                .disabled(disabled || !self.target_active(cx))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.accept_preview(window, cx)
                                })),
                        ),
                )
                .child(
                    div()
                        .w_full()
                        .flex_1()
                        .min_h_0()
                        .p_2()
                        .child(panel.editor.clone()),
                )
                .into_any_element(),
        )
    }
}
