use super::*;
use gpui::{AbsoluteLength, Point};
use std::collections::HashSet;
use ui::{ContextMenu, ContextMenuEntry, PopoverMenu, t};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges_keep_raw_values_and_logical_columns_across_32_and_64() -> anyhow::Result<()> {
        let mut page = Page {
            columns: (0..104).map(|_| "duplicate".to_string()).collect(),
            ..Default::default()
        };
        for row in 0..3 {
            page.push(
                (0..104)
                    .map(|column| Some(format!("{row}-{column}")))
                    .collect(),
            );
        }
        let selection = Selection::Rect {
            anchor: (2, 96),
            head: (0, 30),
        };
        let mut order: Vec<_> = (0..104).collect();
        let selected = selection.area(&page, &order).expect("range");
        let projection = selected.project(&page, false).expect("project");
        assert_eq!(projection.columns.len(), 67);
        assert_eq!(projection.rows.len(), 3);
        assert_eq!(projection.rows[2][66].as_deref(), Some("2-96"));
        assert_eq!(projection.rows[1][33].as_deref(), Some("1-63"));
        order.remove(64);
        order.rotate_right(1);
        let selected = selection.area(&page, &order).expect("filtered columns");
        assert_eq!(selected.columns.len(), 66);
        assert!(!selected.columns.contains(&64));
        assert_eq!(
            Selection::Row(0)
                .area(&page, &order)
                .expect("row")
                .columns
                .first(),
            Some(&103)
        );
        let values = Page {
            columns: vec!["one".into(), "one".into()],
            rows: vec![
                vec![Some("中文\t\n\"quote\"".into()), Some("0012".into())],
                vec![None, Some("NULL".into())],
            ],
            ..Default::default()
        };
        let csv = format_selection(&values, CopyFormat::Csv)?;
        let mut csv = csv::Reader::from_reader(csv.as_bytes());
        assert_eq!(
            csv.records().next().expect("record")?.get(0),
            Some("中文\t\n\"quote\"")
        );
        let json: serde_json::Value =
            serde_json::from_str(&format_selection(&values, CopyFormat::Json)?)?;
        assert_eq!(json["rows"][0][1], "0012");
        assert!(json["rows"][1][0].is_null());
        Ok(())
    }

    #[test]
    fn clipboard_metadata_only_carries_selected_cells_and_preserves_nulls() -> anyhow::Result<()> {
        let mut page = Page::new(&["not_selected", "value"]);
        for value in [
            None,
            Some("NULL"),
            Some("\\N"),
            Some("a\tb\nc"),
            Some("=3+1"),
            Some(""),
        ] {
            page.push(vec![Some("hidden".into()), value.map(str::to_owned)]);
        }
        let area = Selection::Column(1).area(&page, &[1]).expect("area");
        let selected = area.project(&page, false).expect("projection");
        let item = clipboard_item(
            format_selection(&selected, CopyFormat::Tsv)?,
            &selected,
            false,
        );
        let payload = paste_text(&item).expect("grid");
        assert!(!payload.contains("hidden"));
        let parsed: serde_json::Value = serde_json::from_str(&payload)?;
        assert_eq!(parsed["rows"], serde_json::json!(selected.rows));
        Ok(())
    }

    #[test]
    fn sorting_a_loaded_result_is_reversible_and_moves_type_flags_with_the_row() {
        let mut page = Page::new(&["v", "v"]);
        page.push(vec![Some("b".into()), Some("9223372036854775808".into())]);
        page.push(vec![Some("a".into()), Some("2".into())]);
        page.numeric_cells = vec![vec![false, true], vec![false, true]];
        page.binary_cells = vec![vec![true, false], vec![false, false]];
        let (sorted, index) = sort_result(&page, None, Some((1, false)));
        assert_eq!(sorted.rows[0][0].as_deref(), Some("a"));
        assert_eq!(sorted.binary_cells[0], [false, false]);
        let (original, _) = sort_result(&sorted, Some(&index), None);
        assert_eq!(original.rows, page.rows);
        assert_eq!(original.binary_cells, page.binary_cells);
    }

    #[test]
    fn visible_window_only_scales_with_viewport() {
        let widths = vec![AbsoluteLength::Pixels(px(100.)); 105];
        for offset in [0., 3200., 6400., 9600.] {
            let range = viewport(&widths, 1, px(offset), px(840.), px(14.));
            assert!(range.contains(&(offset as usize / 100 + 1)));
            assert!(range.len() <= 14);
            assert!(range.start >= 1 && range.end <= 105);
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Selection {
    Cell(usize, usize),
    Row(usize),
    Column(usize),
    Rect {
        anchor: (usize, usize),
        head: (usize, usize),
    },
}

#[derive(Clone, Debug)]
pub(super) struct Area {
    pub rows: Range<usize>,
    pub columns: Vec<usize>,
}

impl Selection {
    pub(super) fn head(self) -> Option<(usize, usize)> {
        match self {
            Self::Cell(row, column) => Some((row, column)),
            Self::Rect { head, .. } => Some(head),
            _ => None,
        }
    }

    fn anchor(self) -> Option<(usize, usize)> {
        if let Self::Rect { anchor, .. } = self {
            Some(anchor)
        } else {
            self.head()
        }
    }

    pub(super) fn area(self, page: &Page, order: &[usize]) -> Option<Area> {
        let (rows, columns) = match self {
            Self::Cell(row, column) => (row..row.checked_add(1)?, vec![column]),
            Self::Column(column) => (0..page.rows.len(), vec![column]),
            Self::Row(row) => (row..row.checked_add(1)?, order.to_vec()),
            Self::Rect {
                anchor: (top, left),
                head: (bottom, right),
            } => {
                let left = order.iter().position(|index| *index == left)?;
                let right = order.iter().position(|index| *index == right)?;
                (
                    top.min(bottom)..top.max(bottom).checked_add(1)?,
                    order.get(left.min(right)..=left.max(right))?.to_vec(),
                )
            }
        };
        (rows.end <= page.rows.len()
            && !columns.is_empty()
            && columns.iter().all(|index| *index < page.columns.len()))
        .then_some(Area { rows, columns })
    }

    #[cfg(test)]
    pub(super) fn project(self, page: &Page) -> Option<Page> {
        self.area(page, &(0..page.columns.len()).collect::<Vec<_>>())?
            .project(page, true)
    }
}

impl Area {
    pub(super) fn project(&self, page: &Page, for_agent: bool) -> Option<Page> {
        let mut result = Page {
            truncated: page.truncated,
            ..Page::default()
        };
        result.columns = self
            .columns
            .iter()
            .map(|index| page.columns.get(*index).cloned())
            .collect::<Option<_>>()?;
        for index in self.rows.clone() {
            let source = page.rows.get(index)?;
            let sensitive = for_agent && page.sensitive_field(source);
            let mut row = Vec::with_capacity(self.columns.len());
            let mut numeric = Vec::with_capacity(self.columns.len());
            let mut binary = Vec::with_capacity(self.columns.len());
            for &column in &self.columns {
                let value = source.get(column)?;
                let label = page.columns.get(column)?;
                // A projected "column" cell must never masquerade as the original
                // metadata discriminator and turn another cell into a definition.
                row.push(
                    if for_agent
                        && (sensitive && label.eq_ignore_ascii_case("value")
                            || label.eq_ignore_ascii_case("definition")
                                && self.columns.first() != Some(&0))
                    {
                        value.as_ref().map(|_| "[redacted]".into())
                    } else {
                        value.clone()
                    },
                );
                numeric.push(
                    *page
                        .numeric_cells
                        .get(index)
                        .and_then(|flags| flags.get(column))
                        .unwrap_or(&false),
                );
                binary.push(
                    *page
                        .binary_cells
                        .get(index)
                        .and_then(|flags| flags.get(column))
                        .unwrap_or(&false),
                );
            }
            result.rows.push(row);
            result.numeric_cells.push(numeric);
            result.binary_cells.push(binary);
        }
        Some(result)
    }
}

// Spreadsheet-safe text can lose cell boundaries, type and leading formula
// characters. Carry only the actual selection for the local paste preview.
fn clipboard_item(text: String, page: &Page, headers: bool) -> ClipboardItem {
    let columns = if headers {
        page.columns.as_slice()
    } else {
        &[]
    };
    ClipboardItem::new_string_with_json_metadata(
        text,
        serde_json::json!({
            "luma_grid":1,"columns":columns,"rows":page.rows,
        }),
    )
}

pub(super) fn paste_text(item: &ClipboardItem) -> Option<String> {
    if let Some(payload) = item.metadata()
        && payload.len() <= database_core::MAX_BYTES
        && payload.contains("\"luma_grid\":1")
        && serde_json::from_str::<serde_json::Value>(payload)
            .ok()
            .and_then(|value| value.get("luma_grid")?.as_u64())
            == Some(1)
    {
        return Some(payload.clone());
    }
    item.text()
}

#[derive(Clone, Copy)]
pub(super) enum CopyFormat {
    Tsv,
    Headers,
    Csv,
    Json,
}

fn format_selection(page: &Page, format: CopyFormat) -> anyhow::Result<String> {
    if matches!(format, CopyFormat::Json) {
        // Arrays preserve duplicate labels, NULL and numeric spelling without parsing a float.
        return Ok(serde_json::to_string(
            &serde_json::json!({"columns":page.columns, "rows":page.rows}),
        )?);
    }
    let mut writer = csv::WriterBuilder::new()
        .delimiter(if matches!(format, CopyFormat::Csv) {
            b','
        } else {
            b'\t'
        })
        .from_writer(Vec::new());
    if !matches!(format, CopyFormat::Tsv) {
        writer.write_record(page.columns.iter().map(|value| transfer::csv_text(value)))?;
    }
    for (index, row) in page.rows.iter().enumerate() {
        writer.write_record(row.iter().enumerate().map(|(column, value)| {
            match value {
                None => "\\N".into(),
                Some(text)
                    if page
                        .numeric_cells
                        .get(index)
                        .and_then(|row| row.get(column))
                        == Some(&true) =>
                {
                    text.clone()
                }
                Some(text) => transfer::csv_text(text),
            }
        }))?;
    }
    let mut bytes = writer.into_inner()?;
    if bytes.last() == Some(&b'\n') {
        bytes.pop();
    }
    Ok(String::from_utf8(bytes)?)
}

pub(super) struct GridColumns {
    #[cfg(all(test, target_os = "macos"))]
    pub rendered: std::cell::Cell<(usize, usize)>,
    pub names: Vec<String>,
    pub widths: Entity<ResizableColumnsState>,
    saved: Vec<AbsoluteLength>,
    order: Vec<usize>,
    pinned: Option<usize>,
    hidden: HashSet<usize>,
    local_order: Option<(usize, bool, Vec<usize>)>,
}

fn integer_column(page: &Page, column: usize) -> bool {
    numeric_column(page, column)
        && page.rows.iter().all(|row| {
            row.get(column).is_some_and(|value| {
                value
                    .as_ref()
                    .is_none_or(|text| text.parse::<i128>().is_ok())
            })
        })
}

fn sort_result(
    page: &Page,
    previous: Option<&[usize]>,
    sort: Option<(usize, bool)>,
) -> (Page, Vec<usize>) {
    let original = |index: usize| {
        previous
            .and_then(|rows| rows.get(index))
            .copied()
            .unwrap_or(index)
    };
    let mut order: Vec<_> = (0..page.rows.len()).collect();
    if let Some((column, descending)) = sort {
        let numeric = integer_column(page, column);
        let value = |row: usize| page.rows.get(row)?.get(column)?.as_deref();
        order.sort_by(|&left, &right| {
            let ascending = if numeric {
                let integer = |row| value(row)?.parse::<i128>().ok();
                integer(left).cmp(&integer(right))
            } else {
                value(left).cmp(&value(right))
            };
            let direction = if descending {
                ascending.reverse()
            } else {
                ascending
            };
            direction.then_with(|| original(left).cmp(&original(right)))
        });
    } else {
        order.sort_by_key(|&row| original(row));
    }
    let mut sorted = page.clone();
    for (new, &old) in order.iter().enumerate() {
        if let Some(source) = page.rows.get(old)
            && let Some(target) = sorted.rows.get_mut(new)
        {
            target.clone_from(source);
        }
        for (before, after) in [
            (&page.numeric_cells, &mut sorted.numeric_cells),
            (&page.binary_cells, &mut sorted.binary_cells),
        ] {
            if let Some(target) = after.get_mut(new) {
                *target = before.get(old).cloned().unwrap_or_default();
            }
        }
    }
    (sorted, order.into_iter().map(original).collect())
}

fn preferred_width(page: &Page, column: usize, sample: usize) -> AbsoluteLength {
    let text_width = |text: &str| {
        text.chars()
            .take(96)
            .map(|ch| if ch.is_ascii() { 1usize } else { 2 })
            .sum::<usize>()
    };
    let header = page.columns.get(column).map_or(0, |name| text_width(name));
    let metadata = page
        .table_origin
        .as_ref()
        .and_then(|origin| origin.column_metadata(column));
    let caption = header
        + metadata.map_or(0, |(kind, primary, foreign)| {
            kind.len().min(12) + 2 + usize::from(primary || foreign) * 3
        });
    let longest = page
        .rows
        .iter()
        .take(sample)
        .filter_map(|row| row.get(column)?.as_deref())
        .map(text_width)
        .max()
        .unwrap_or_default();
    rems((longest.max(caption) as f32 * 0.59 + 2.3).clamp(6., 36.)).into()
}

impl GridColumns {
    fn create_widths(order: &[usize], saved: &[AbsoluteLength]) -> ResizableColumnsState {
        let mut widths = vec![AbsoluteLength::from(rems(4.35))];
        let mut behavior = vec![TableResizeBehavior::None];
        for &column in order {
            widths.push(
                saved
                    .get(column)
                    .copied()
                    .unwrap_or_else(|| rems(8.).into()),
            );
            behavior.push(TableResizeBehavior::MinSize(4.));
        }
        ResizableColumnsState::new(widths.len(), widths, behavior)
    }

    fn pinned_count(&self) -> usize {
        1 + usize::from(self.pinned.is_some())
    }

    fn rebuild(&mut self, cx: &mut App) {
        for (column, width) in self
            .order
            .iter()
            .zip(self.widths.read(cx).widths().iter().skip(1))
        {
            if let Some(saved) = self.saved.get_mut(*column) {
                *saved = *width;
            }
        }
        self.order = self
            .pinned
            .into_iter()
            .chain(
                (0..self.names.len())
                    .filter(|index| Some(*index) != self.pinned && !self.hidden.contains(index)),
            )
            .collect();
        self.widths = cx.new(|_| Self::create_widths(&self.order, &self.saved));
    }
}

fn viewport(
    widths: &[AbsoluteLength],
    pinned: usize,
    offset: Pixels,
    width: Pixels,
    rem: Pixels,
) -> Range<usize> {
    let mut start = pinned;
    let mut end = widths.len();
    let mut position = px(0.);
    for (index, length) in widths.iter().enumerate().skip(pinned) {
        position += length.to_pixels(rem);
        if position <= offset {
            start = index + 1;
        }
        if position >= offset + width {
            end = (index + 3).min(widths.len());
            break;
        }
    }
    start.saturating_sub(2).max(pinned).min(end)..end
}

#[derive(Clone, Copy)]
struct RangeDrag {
    console: gpui::EntityId,
    anchor: (usize, usize),
}

#[derive(Clone, Copy)]
enum LayoutChange {
    Fit(usize),
    Hide(usize),
    Pin(usize),
    Restore,
}

impl Console {
    pub(super) fn visible_columns(&self) -> Vec<usize> {
        self.grid_columns
            .as_ref()
            .map(|grid| grid.order.clone())
            .unwrap_or_default()
    }

    pub(super) fn selected_area(&self) -> Option<Area> {
        self.selection?
            .area(self.page.as_deref()?, &self.grid_columns.as_ref()?.order)
    }

    pub(super) fn prepare_columns(&mut self, cx: &mut Context<Self>) {
        let Some(page) = &self.page else { return };
        if let Some(columns) = &mut self.grid_columns {
            columns.local_order = None;
        }
        let interaction = self.interaction.read(cx);
        interaction.set_scroll_offset(point(px(0.), px(0.)));
        if self
            .grid_columns
            .as_ref()
            .is_some_and(|columns| columns.names == page.columns)
        {
            return;
        }
        interaction
            .horizontal_scroll_handle
            .set_offset(point(px(0.), px(0.)));
        let saved: Vec<_> = (0..page.columns.len())
            .map(|column| preferred_width(page, column, 40))
            .collect();
        let order: Vec<_> = (0..page.columns.len()).collect();
        let widths = cx.new(|_| GridColumns::create_widths(&order, &saved));
        self.grid_columns = Some(GridColumns {
            #[cfg(all(test, target_os = "macos"))]
            rendered: Default::default(),
            names: page.columns.clone(),
            widths,
            saved,
            order,
            pinned: None,
            hidden: HashSet::new(),
            local_order: None,
        });
    }

    fn layout_change(&mut self, change: LayoutChange, cx: &mut Context<Self>) {
        if self.edit.is_some() {
            return;
        }
        let (Some(grid), Some(page)) = (&mut self.grid_columns, &self.page) else {
            return;
        };
        match change {
            LayoutChange::Fit(column) => {
                let Some(index) = grid.order.iter().position(|item| *item == column) else {
                    return;
                };
                let width = preferred_width(page, column, page.rows.len());
                grid.widths.update(cx, |widths, cx| {
                    widths.set_column_configuration(
                        index + 1,
                        width,
                        TableResizeBehavior::MinSize(4.),
                    );
                    cx.notify();
                });
                cx.notify();
                return;
            }
            LayoutChange::Hide(column) if grid.order.len() > 1 => {
                grid.hidden.insert(column);
                if grid.pinned == Some(column) {
                    grid.pinned = None;
                }
            }
            LayoutChange::Pin(column) if grid.order.len() > 1 => {
                grid.pinned = (grid.pinned != Some(column)).then_some(column);
            }
            LayoutChange::Restore => {
                grid.pinned = None;
                grid.hidden.clear();
            }
            _ => return,
        }
        grid.rebuild(cx);
        if self.selection.is_some_and(|selection| {
            matches!(selection, Selection::Rect { .. })
                || selection
                    .area(page, &grid.order)
                    .is_none_or(|area| area.columns.iter().any(|c| grid.hidden.contains(c)))
        }) {
            self.selection = None;
        }
        self.interaction
            .read(cx)
            .horizontal_scroll_handle
            .set_offset(point(px(0.), px(0.)));
        cx.notify();
    }

    pub(super) fn copy_as(&mut self, format: CopyFormat, cx: &mut Context<Self>) {
        let (Some(area), Some(page)) = (self.selected_area(), self.page.clone()) else {
            return;
        };
        if self.running.is_some() || self.has_drafts() {
            return;
        }
        let original = page.clone();
        self.copy_task = Some(cx.spawn(async move |view, cx| {
            let result = cx
                .background_spawn(async move {
                    let projected = area
                        .project(&page, false)
                        .ok_or_else(|| anyhow::anyhow!("Incomplete selection"))?;
                    format_selection(&projected, format).map(|text| {
                        clipboard_item(text, &projected, !matches!(format, CopyFormat::Tsv))
                    })
                })
                .await;
            view.update(cx, |view, cx| {
                view.copy_task = None;
                if !view
                    .page
                    .as_ref()
                    .is_some_and(|current| Arc::ptr_eq(current, &original))
                {
                    return;
                }
                match result {
                    Ok(item) => cx.write_to_clipboard(item),
                    Err(_) => {
                        view.error = Some(t("Could not copy selection").into());
                        cx.notify();
                    }
                }
            })
            .log_err();
        }));
    }

    pub(super) fn copy(&mut self, cx: &mut Context<Self>) {
        if self.running.is_some() || self.has_drafts() {
            return;
        }
        self.copy_task = None;
        let Some(page) = &self.page else { return };
        let value = match self.selection {
            Some(Selection::Cell(row, column)) => {
                let Some(value) = page.rows.get(row).and_then(|values| values.get(column)) else {
                    return;
                };
                value.clone().unwrap_or_else(|| "NULL".into())
            }
            Some(Selection::Row(row)) => {
                let Some(values) = page.rows.get(row) else {
                    return;
                };
                self.visible_columns()
                    .iter()
                    .map(|column| clipboard_field(values.get(*column).and_then(Option::as_deref)))
                    .collect::<Vec<_>>()
                    .join("\t")
            }
            Some(Selection::Column(column)) => page
                .rows
                .iter()
                .map(|row| clipboard_field(row.get(column).and_then(Option::as_deref)))
                .collect::<Vec<_>>()
                .join("\n"),
            Some(Selection::Rect { .. }) => {
                self.copy_as(CopyFormat::Tsv, cx);
                return;
            }
            None => return,
        };
        if let Some(selected) = self
            .selected_area()
            .and_then(|area| area.project(page, false))
        {
            cx.write_to_clipboard(clipboard_item(value, &selected, false));
        }
    }
    pub(super) fn select_page(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(last_row) = self
            .page
            .as_ref()
            .and_then(|page| page.rows.len().checked_sub(1))
        else {
            return;
        };
        let Some(grid) = &self.grid_columns else {
            return;
        };
        if let (Some(&first), Some(&last)) = (grid.order.first(), grid.order.last()) {
            self.select(
                Selection::Rect {
                    anchor: (0, first),
                    head: (last_row, last),
                },
                false,
                window,
                cx,
            );
        }
    }

    fn navigate(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let modifiers = event.keystroke.modifiers;
        if self.edit.is_some() || modifiers.number_of_modifiers() != u8::from(modifiers.shift) {
            return;
        }
        let (Some(grid), Some(page)) = (&self.grid_columns, &self.page) else {
            return;
        };
        let Some(max_row) = self.grid_row_count(page).checked_sub(1) else {
            return;
        };
        let Some(&first) = grid.order.first() else {
            return;
        };
        let (row, column) = match self.selection {
            Some(Selection::Column(column)) => (0, column),
            Some(Selection::Row(row)) => (row, first),
            selection => selection.and_then(Selection::head).unwrap_or((0, first)),
        };
        let first_cell = self.selection.is_none();
        let index = grid
            .order
            .iter()
            .position(|index| *index == column)
            .unwrap_or_default();
        let (row, index) = match event.keystroke.key.as_str() {
            "left" => (row, index.saturating_sub(1)),
            "right" => (row, index + usize::from(!first_cell)),
            "up" => (row.saturating_sub(1), index),
            "down" => (row + usize::from(!first_cell), index),
            "home" => (row, 0),
            "end" => (row, grid.order.len() - 1),
            "pageup" | "pagedown" => {
                let scroll = self.interaction.read(cx).scroll_handle.0.borrow();
                let jump = scroll
                    .last_item_size
                    .filter(|item| item.contents.height > px(0.))
                    .map(|item| {
                        (scroll.base_handle.bounds().size.height
                            / (item.contents.height / (max_row + 1) as f32))
                            .floor() as usize
                    })
                    .unwrap_or(1)
                    .max(1);
                (
                    if event.keystroke.key == "pageup" {
                        row.saturating_sub(jump)
                    } else {
                        row.saturating_add(jump)
                    },
                    index,
                )
            }
            "escape" => {
                if let Some(head) = self
                    .selection
                    .and_then(Selection::head)
                    .filter(|_| matches!(self.selection, Some(Selection::Rect { .. })))
                {
                    self.selection = Some(Selection::Cell(head.0, head.1));
                } else if !self.grid_only() {
                    self.output_mode = OutputMode::Split;
                    self.sync_search_target(window, cx);
                    self.editor.focus_handle(cx).focus(window, cx);
                } else if self.selection.take().is_none() {
                    return;
                }
                cx.notify();
                cx.stop_propagation();
                return;
            }
            "enter" => {
                if self.can_edit() {
                    self.edit_cell(window, cx);
                } else {
                    self.inspect(window, cx);
                }
                cx.stop_propagation();
                return;
            }
            _ => return,
        };
        let row = row.min(max_row);
        let Some(&column) = grid.order.get(index.min(grid.order.len() - 1)) else {
            return;
        };
        let selected = if modifiers.shift {
            let anchor = self
                .selection
                .and_then(Selection::anchor)
                .unwrap_or((0, first));
            Selection::Rect {
                anchor,
                head: (row, column),
            }
        } else {
            Selection::Cell(row, column)
        };
        self.reveal_cell(row, column, window, cx);
        self.select(selected, false, window, cx);
        cx.stop_propagation();
    }

    pub(super) fn reveal_cell(
        &mut self,
        row: usize,
        column: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(grid) = self.grid_columns.as_mut() {
            if grid.hidden.remove(&column) {
                grid.rebuild(cx);
            }
            let handle = &self.interaction.read(cx).horizontal_scroll_handle;
            let widths = grid.widths.read(cx);
            if let Some(index) = grid.order.iter().position(|item| *item == column)
                && index + 1 >= grid.pinned_count()
            {
                let pinned = widths.pinned_width(grid.pinned_count(), window.rem_size());
                let left = widths.pinned_width(index + 1, window.rem_size()) - pinned;
                let right = widths.pinned_width(index + 2, window.rem_size()) - pinned;
                let offset = -handle.offset().x;
                let viewport = handle.bounds().size.width;
                if left < offset || viewport <= px(0.) {
                    handle.set_offset(point(-left, px(0.)));
                } else if right > offset + viewport {
                    handle.set_offset(point((viewport - right).max(-left), px(0.)));
                }
            }
        }
        self.interaction
            .read(cx)
            .scroll_handle
            .scroll_to_item(row, ScrollStrategy::Nearest);
    }

    fn drag_selection(
        &mut self,
        drag: RangeDrag,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !cx.has_active_drag() || drag.console != cx.entity_id() || self.edit.is_some() {
            return;
        }
        let (Some(grid), Some(page)) = (&self.grid_columns, &self.page) else {
            return;
        };
        let Some(last_row) = self.grid_row_count(page).checked_sub(1) else {
            return;
        };
        let state = self.interaction.read(cx);
        let handle = &state.horizontal_scroll_handle;
        let (bounds, height) = {
            let scroll = state.scroll_handle.0.borrow();
            let Some(item) = scroll.last_item_size else {
                return;
            };
            // GPUI's ItemSize.item is the viewport, not a row. The content
            // height includes all rows, including the ones not mounted.
            (
                scroll.base_handle.bounds(),
                item.contents.height / (last_row + 1) as f32,
            )
        };
        if height <= px(0.) {
            return;
        }
        let widths = grid.widths.read(cx).widths();
        let scroll = |value: Pixels, start: Pixels, end: Pixels| {
            if value < start + px(10.) {
                px(18.)
            } else if value > end - px(10.) {
                px(-18.)
            } else {
                px(0.)
            }
        };
        let horizontal = scroll(position.x, bounds.left(), bounds.right());
        let vertical = scroll(position.y, bounds.top(), bounds.bottom());
        let previous = handle.offset();
        let previous_row = state.scroll_offset();
        let total = grid
            .widths
            .read(cx)
            .scrollable_width(grid.pinned_count(), window.rem_size());
        let offset = (previous.x + horizontal)
            .clamp((handle.bounds().size.width - total).min(px(0.)), px(0.));
        let top = (previous_row.y + vertical).clamp(
            (bounds.size.height - height * (last_row + 1) as f32).min(px(0.)),
            px(0.),
        );
        handle.set_offset(point(offset, px(0.)));
        state.set_scroll_offset(point(px(0.), top));
        let row = (((position.y - bounds.top() - top) / height).floor() as usize).min(last_row);
        let mut right = bounds.left();
        let mut column = drag.anchor.1;
        for (index, width) in widths.iter().enumerate() {
            if index == grid.pinned_count() {
                right += offset;
            }
            right += width.to_pixels(window.rem_size());
            if index != 0
                && let Some(&current) = grid.order.get(index - 1)
            {
                column = current;
                if position.x < right {
                    break;
                }
            }
        }
        if self.selection.and_then(Selection::anchor) != Some(drag.anchor) {
            state.focus_handle.clone().focus(window, cx);
        }
        self.detail = None;
        self.selection = Some(Selection::Rect {
            anchor: drag.anchor,
            head: (row, column),
        });
        if offset != previous.x || top != previous_row.y {
            let generation = self.drag_generation;
            let view = cx.weak_entity();
            window.on_next_frame(move |window, cx| {
                if cx.has_active_drag()
                    && let Some(view) = view.upgrade()
                {
                    view.update(cx, |view, cx| {
                        if view.drag_generation == generation {
                            view.drag_selection(drag, window.mouse_position(), window, cx);
                        }
                    });
                }
            });
        }
        cx.notify();
    }

    fn sort_loaded_result(&mut self, sort: Option<(usize, bool)>, cx: &mut Context<Self>) {
        let Some(page) = self.page.clone().filter(|page| self.current_page(page, cx)) else {
            return;
        };
        if self.exporting.is_some()
            || !self.source.engine.is_sql()
            || !matches!(self.operation, Operation::Query(_))
        {
            return;
        }
        let previous = self
            .grid_columns
            .as_ref()
            .and_then(|grid| grid.local_order.as_ref())
            .map(|(_, _, indices)| indices.clone());
        let selected = self.selection;
        let original = page.clone();
        self.running = Some(cx.spawn(async move |view, cx| {
            let (sorted, order) = cx
                .background_spawn(async move { sort_result(&page, previous.as_deref(), sort) })
                .await;
            view.update(cx, |view, cx| {
                view.running = None;
                if view.current_page(&original, cx)
                    && view.replace_loaded_result(&original, Arc::new(sorted))
                {
                    if let Some(columns) = &mut view.grid_columns {
                        columns.local_order =
                            sort.map(|(column, descending)| (column, descending, order));
                    }
                    view.selection =
                        selected.filter(|selection| matches!(selection, Selection::Column(_)));
                    view.detail = None;
                    view.finder = None;
                    view.interaction
                        .read(cx)
                        .set_scroll_offset(point(px(0.), px(0.)));
                }
                cx.notify();
            })
            .log_err();
        }));
        cx.notify();
    }

    pub(super) fn layout_menu(
        &self,
        menu: ContextMenu,
        column: usize,
        console: &gpui::WeakEntity<Self>,
    ) -> ContextMenu {
        let Some(grid) = self.grid_columns.as_ref() else {
            return menu;
        };
        let menu = menu.when(
            self.source.engine.is_sql()
                && matches!(self.operation, Operation::Query(_))
                && self.page.as_ref().is_some_and(|page| page.rows.len() > 1),
            |mut menu| {
                let kind = if self
                    .page
                    .as_ref()
                    .is_some_and(|page| integer_column(page, column))
                {
                    "INTEGER"
                } else {
                    "TEXT"
                };
                menu = menu
                    .separator()
                    .header(format!("{} · {kind}", t("Current page")));
                for (label, direction) in [
                    (t("Sort ascending"), Some(false)),
                    (t("Sort descending"), Some(true)),
                    (t("Reset"), None),
                ] {
                    if direction.is_none() && grid.local_order.is_none() {
                        continue;
                    }
                    let weak = console.clone();
                    let original = self.page.clone();
                    menu = menu.entry(label, None, move |_, cx| {
                        weak.update(cx, |view, cx| {
                            if original
                                .as_ref()
                                .is_some_and(|page| view.current_page(page, cx))
                            {
                                view.sort_loaded_result(
                                    direction.map(|descending| (column, descending)),
                                    cx,
                                );
                            }
                        })
                        .log_err();
                    });
                }
                menu
            },
        );
        let pinned = grid.pinned == Some(column);
        let action = |name, icon, change| {
            let view = console.clone();
            let page = self.page.clone();
            ContextMenuEntry::new(name)
                .icon(icon)
                .handler(move |_, cx| {
                    view.update(cx, |view, cx| {
                        if page
                            .as_ref()
                            .zip(view.page.as_ref())
                            .is_some_and(|(before, current)| Arc::ptr_eq(before, current))
                        {
                            view.layout_change(change, cx);
                        }
                    })
                    .log_err();
                })
        };
        menu.separator()
            .item(action(
                t("Fit column to data"),
                IconName::Maximize,
                LayoutChange::Fit(column),
            ))
            .when(grid.order.len() > 1, |menu| {
                menu.item(action(
                    if pinned {
                        t("Unpin column")
                    } else {
                        t("Pin column")
                    },
                    if pinned {
                        IconName::Unpin
                    } else {
                        IconName::Pin
                    },
                    LayoutChange::Pin(column),
                ))
                .item(action(
                    t("Hide column"),
                    IconName::EyeOff,
                    LayoutChange::Hide(column),
                ))
            })
            .when(!grid.hidden.is_empty() || grid.pinned.is_some(), |menu| {
                menu.item(action(
                    t("Restore column layout"),
                    IconName::Eye,
                    LayoutChange::Restore,
                ))
            })
    }

    pub(super) fn selection_tools(&self, cx: &Context<Self>) -> impl IntoElement {
        let area = self.selected_area();
        let count = area
            .as_ref()
            .map(|area| format!("{} × {}", area.rows.len(), area.columns.len()));
        let view = cx.weak_entity();
        let page = self.page.clone();
        let disabled = area.is_none() || self.has_drafts() || self.running.is_some();
        h_flex()
            .gap_0p5()
            .when_some(count, |bar, text| {
                bar.child(Label::new(text).size(LabelSize::Small).color(Color::Accent))
            })
            .when(
                self.grid_columns
                    .as_ref()
                    .is_some_and(|grid| !grid.hidden.is_empty()),
                |bar| {
                    bar.child(
                        tool(
                            "show-hidden-columns",
                            IconName::EyeOff,
                            t("Restore column layout"),
                        )
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.layout_change(LayoutChange::Restore, cx)
                        })),
                    )
                },
            )
            .child(
                tool("copy-selection", IconName::Copy, t("Copy selection"))
                    .disabled(disabled)
                    .tooltip(Tooltip::for_action_title(
                        t("Copy selection"),
                        &editor::actions::Copy,
                    ))
                    .on_click(cx.listener(|this, _, _, cx| this.copy(cx))),
            )
            .child(
                PopoverMenu::new("copy-format")
                    .trigger_with_tooltip(
                        tool(
                            "copy-choices",
                            IconName::ChevronDown,
                            t("Copy selection as"),
                        )
                        .disabled(disabled),
                        Tooltip::text(t("Copy selection as")),
                    )
                    .menu(move |window, cx| {
                        let page = page.as_ref()?.clone();
                        let view = view.clone();
                        Some(ContextMenu::build(window, cx, |mut menu, _, _| {
                            for (name, format) in [
                                (t("TSV"), CopyFormat::Tsv),
                                (t("TSV with headers"), CopyFormat::Headers),
                                (t("CSV with headers"), CopyFormat::Csv),
                                (t("JSON with column names"), CopyFormat::Json),
                            ] {
                                let page = page.clone();
                                let view = view.clone();
                                menu = menu.entry(name, None, move |_, cx| {
                                    view.update(cx, |view, cx| {
                                        if view
                                            .page
                                            .as_ref()
                                            .is_some_and(|current| Arc::ptr_eq(current, &page))
                                        {
                                            view.copy_as(format, cx);
                                        }
                                    })
                                    .log_err();
                                });
                            }
                            menu
                        }))
                    })
                    .anchor(gpui::Anchor::TopRight),
            )
    }
    fn context_cell(
        &self,
        id: (&'static str, usize),
        selection: Selection,
        cell: impl IntoElement + 'static,
        cx: &Context<Self>,
    ) -> AnyElement {
        if self.snapshot || self.edit.is_some() {
            return cell.into_any_element();
        }
        let view = cx.weak_entity();
        ui::right_click_menu(id)
            .trigger(move |_, _, _| cell)
            .maybe_menu(move |window, cx| {
                view.update(cx, |this, cx| {
                    let selection = match selection {
                        Selection::Cell(row, column)
                            if matches!(this.selection, Some(Selection::Rect { .. }))
                                && this.selected_area().is_some_and(|area| {
                                    area.rows.contains(&row) && area.columns.contains(&column)
                                }) =>
                        {
                            this.selection.unwrap_or(selection)
                        }
                        _ => selection,
                    };
                    this.select(selection, false, window, cx);
                    this.result_menu(selection, window, cx)
                })
                .ok()
            })
            .into_any_element()
    }

    pub(super) fn grid(&self, page: &Page, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let Some(columns) = &self.grid_columns else {
            return div().into_any_element();
        };
        let interaction = self.interaction.read(cx);
        let handle = &interaction.horizontal_scroll_handle;
        let pinned = columns.pinned_count();
        let width = handle.bounds().size.width;
        let visible = viewport(
            columns.widths.read(cx).widths(),
            pinned,
            -handle.offset().x,
            if width > px(0.) {
                width
            } else {
                window.viewport_size().width
            },
            window.rem_size(),
        );
        let mut slots = Vec::new();
        slots.extend(columns.pinned.map(Some));
        if visible.start > pinned {
            slots.push(None);
        }
        slots.extend(
            visible
                .clone()
                .filter_map(|index| columns.order.get(index - 1).copied())
                .map(Some),
        );
        if visible.end <= columns.order.len() {
            slots.push(None);
        }
        let area = self.selected_area();
        let rows = self.grid_row_count(page);
        let colors = cx.theme().colors();
        let mut headers = vec![
            h_flex()
                .w_full()
                .pr_1()
                .justify_end()
                .child(Label::new("#").size(LabelSize::Small).color(Color::Muted))
                .into_any_element(),
        ];
        for slot in &slots {
            let Some(column) = *slot else {
                headers.push(div().into_any_element());
                continue;
            };
            let name = page.columns.get(column).cloned().unwrap_or_default();
            let numeric = numeric_column(page, column);
            let active = area
                .as_ref()
                .is_some_and(|area| area.columns.contains(&column))
                || self
                    .selection
                    .and_then(Selection::head)
                    .is_some_and(|(_, index)| index == column);
            let (kind, primary, foreign) = page
                .table_origin
                .as_ref()
                .and_then(|origin| origin.column_metadata(column))
                .unwrap_or_default();
            let description = format!(
                "{name}  {kind}{}{}",
                if primary { " · PK" } else { "" },
                if foreign { " · FK" } else { "" }
            );
            headers.push(
                self.context_cell(
                    ("column-menu", column),
                    Selection::Column(column),
                    h_flex()
                        .id(("column", column))
                        .cursor_pointer()
                        .w_full()
                        .h(rems(1.4))
                        .px_1()
                        .when(primary, |header| {
                            header.child(
                                Icon::from_path("icons/database_primary_key.svg")
                                    .size(IconSize::XSmall)
                                    .color(Color::Warning),
                            )
                        })
                        .when(foreign, |header| {
                            header.child(
                                Icon::new(IconName::Link)
                                    .size(IconSize::XSmall)
                                    .color(Color::Accent),
                            )
                        })
                        .overflow_hidden()
                        .when(numeric, |header| header.justify_end())
                        .gap_0p5()
                        .when(active, |header| header.bg(colors.text_accent.opacity(0.12)))
                        .hover(|header| header.bg(colors.element_hover))
                        .child(
                            Label::new(name.clone())
                                .single_line()
                                .weight(gpui::FontWeight::SEMIBOLD)
                                .truncate()
                                .when(active, |label| label.color(Color::Accent)),
                        )
                        .children(self.header_decorations(&name, page))
                        .when_some(
                            columns
                                .local_order
                                .as_ref()
                                .filter(|(key, ..)| *key == column),
                            |header, (_, descending, _)| {
                                header.child(
                                    Icon::new(if *descending {
                                        IconName::ArrowDown
                                    } else {
                                        IconName::ArrowUp
                                    })
                                    .size(IconSize::XSmall)
                                    .color(Color::Accent),
                                )
                            },
                        )
                        .when(!kind.is_empty(), |header| {
                            header.child(
                                Label::new(kind.to_owned())
                                    .size(LabelSize::XSmall)
                                    .color(Color::Muted)
                                    .truncate(),
                            )
                        })
                        .when(columns.pinned == Some(column), |header| {
                            header.child(
                                Icon::new(IconName::Pin)
                                    .size(IconSize::XSmall)
                                    .color(Color::Muted),
                            )
                        })
                        .tooltip(Tooltip::text(description))
                        .on_click(cx.listener(
                            move |this, event: &gpui::ClickEvent, window, cx| {
                                if this.edit.is_some() {
                                    return;
                                }
                                if event.click_count() > 1 {
                                    this.layout_change(LayoutChange::Fit(column), cx);
                                    return;
                                }
                                this.select(Selection::Column(column), false, window, cx);
                            },
                        )),
                    cx,
                ),
            );
        }
        div()
            .size_full()
            .overflow_hidden()
            .key_context("DatabaseGrid")
            .on_action(cx.listener(|this, _: &editor::actions::Copy, _, cx| this.copy(cx)))
            .on_action(
                cx.listener(|this, _: &editor::actions::SelectAll, window, cx| {
                    this.select_page(window, cx)
                }),
            )
            .on_action(cx.listener(|this, _: &editor::actions::Paste, window, cx| {
                this.paste_cells(window, cx)
            }))
            .on_action(cx.listener(|this, _: &FindInPage, window, cx| this.open_find(window, cx)))
            .on_action(
                cx.listener(|this, _: &CopyWithHeaders, _, cx| {
                    this.copy_as(CopyFormat::Headers, cx)
                }),
            )
            .on_action(cx.listener(|this, _: &EditCell, window, cx| this.edit_cell(window, cx)))
            .on_action(cx.listener(|this, _: &InspectCell, window, cx| this.inspect(window, cx)))
            .on_action(cx.listener(|this, _: &AddRow, window, cx| this.add_row(false, window, cx)))
            .on_action(
                cx.listener(|this, _: &DuplicateRow, window, cx| this.add_row(true, window, cx)),
            )
            .on_action(
                cx.listener(|this, _: &DeleteRow, window, cx| this.submit_edit(true, window, cx)),
            )
            .on_action(
                cx.listener(|this, _: &UndoGridChange, window, cx| this.undo_edit(window, cx)),
            )
            .on_action(
                cx.listener(|this, _: &ReviewGridChanges, window, cx| {
                    this.review_edits(window, cx)
                }),
            )
            .on_action(
                cx.listener(|this, _: &FilterRows, window, cx| this.focus_filter(window, cx)),
            )
            .on_action(cx.listener(|this, _: &RefreshRows, window, cx| {
                if !this.snapshot && this.location().is_some() && !this.has_drafts() {
                    this.refresh_rows(window, cx)
                }
            }))
            .on_drag_move(cx.listener(
                |this, event: &gpui::DragMoveEvent<RangeDrag>, window, cx| {
                    this.drag_generation = this.drag_generation.wrapping_add(1);
                    this.drag_selection(*event.drag(cx), event.event.position, window, cx);
                },
            ))
            .on_key_down(cx.listener(Self::navigate))
            .child(
                Table::new(headers.len())
                    .interactable(&self.interaction)
                    .width_config(ColumnWidthConfig::Resizable(columns.widths.clone()))
                    .header(headers)
                    .disable_base_style()
                    .pin_cols(pinned)
                    .column_window(visible)
                    .hide_row_borders()
                    .hide_row_hover()
                    .map_row(|(index, row), _, cx| {
                        let colors = cx.theme().colors();
                        row.when(index % 2 == 1, |row| row.bg(colors.text.opacity(0.025)))
                            .hover(|row| row.bg(colors.text_accent.opacity(0.08)))
                            .into_any_element()
                    })
                    .empty_table_callback(|_, _| {
                        Label::new(ui::t("No rows"))
                            .color(Color::Muted)
                            .into_any_element()
                    })
                    .uniform_list(
                        "database-results",
                        rows,
                        cx.processor(move |this, rows: Range<usize>, _, cx| {
                            #[cfg(all(test, target_os = "macos"))]
                            if rows.len() > 1
                                && let Some(columns) = &this.grid_columns
                            {
                                columns
                                    .rendered
                                    .set((rows.len(), slots.iter().flatten().count()));
                            }
                            rows.map(|row| this.cells(row, &slots, area.as_ref(), cx))
                                .collect()
                        }),
                    ),
            )
            .into_any_element()
    }

    pub(super) fn grid_row_number(&self, row: usize) -> u64 {
        match &self.operation {
            Operation::Browse { offset, .. } if self.source.engine != Engine::Redis => {
                offset.saturating_add(row as u64 + 1)
            }
            Operation::Query(_) => self.query_offset().saturating_add(row as u64 + 1),
            _ => row as u64 + 1,
        }
    }

    fn cells(
        &self,
        row: usize,
        columns: &[Option<usize>],
        area: Option<&Area>,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let row_number = self.grid_row_number(row);
        let colors = cx.theme().colors();
        let active = area.is_some_and(|area| area.rows.contains(&row))
            || self
                .selection
                .and_then(Selection::head)
                .is_some_and(|(index, _)| row == index);
        let mut cells = vec![
            self.context_cell(
                ("row-menu", row),
                Selection::Row(row),
                h_flex()
                    .id(("row", row))
                    .h(rems(1.75))
                    .w_full()
                    .justify_end()
                    .px_2()
                    .border_r_1()
                    .border_b_1()
                    .border_color(colors.border_variant)
                    .bg(colors.panel_background)
                    .when(active, |cell| cell.bg(colors.text_accent.opacity(0.16)))
                    .hover(|cell| cell.bg(colors.element_hover))
                    .cursor_pointer()
                    .child(
                        Label::new(format!(
                            "{}{row_number}",
                            self.draft_marker(row, None).unwrap_or_default()
                        ))
                        .size(LabelSize::Small)
                        .buffer_font(cx)
                        .color(if active {
                            Color::Accent
                        } else {
                            Color::Muted
                        }),
                    )
                    .on_click(cx.listener(move |this, _, window, cx| {
                        if this.edit.is_none() {
                            this.select(Selection::Row(row), false, window, cx);
                        }
                    })),
                cx,
            ),
        ];
        let placeholder = Color::Custom(colors.text.opacity(0.7));
        let values = self.page.as_ref().and_then(|page| page.rows.get(row));
        let numbers = self
            .page
            .as_ref()
            .and_then(|page| page.numeric_cells.get(row));
        for slot in columns {
            let Some(column) = *slot else {
                cells.push(div().into_any_element());
                continue;
            };
            let value = values
                .and_then(|row| row.get(column))
                .and_then(Option::as_deref);
            let value = self.draft_value(row, column, value);
            let marker = self.draft_marker(row, Some(column));
            let label = match value {
                None => Label::new("NULL")
                    .size(LabelSize::Small)
                    .italic()
                    .color(placeholder),
                Some("NULL") => Label::new("\"NULL\""),
                Some("") => Label::new("\"\"").italic().color(placeholder),
                Some(value) => Label::new(
                    value
                        .chars()
                        .take(256)
                        .map(|character| match character {
                            '\n' => '↵',
                            '\r' => '␍',
                            '\t' => '⇥',
                            other => other,
                        })
                        .collect::<String>(),
                ),
            };
            let numeric = numbers
                .and_then(|flags| flags.get(column))
                .copied()
                .unwrap_or(false);
            let selected_cell = self.selection.and_then(Selection::head) == Some((row, column));
            let selected =
                area.is_some_and(|area| area.rows.contains(&row) && area.columns.contains(&column));
            let index = row * self.page.as_ref().map_or(1, |page| page.columns.len()) + column;
            let drag = RangeDrag {
                console: cx.entity_id(),
                anchor: (row, column),
            };
            let inline = self.inline_editor(row, column);
            cells.push(
                self.context_cell(
                    ("cell-menu", index),
                    Selection::Cell(row, column),
                    h_flex()
                        .id(("cell", index))
                        .h(rems(1.75))
                        .w_full()
                        .px_2()
                        .border_r_1()
                        .border_b_1()
                        .border_color(colors.border_variant.opacity(0.75))
                        .overflow_hidden()
                        .cursor_pointer()
                        .when(numeric, |cell| cell.justify_end())
                        .when(self.find_matches(row, column), |cell| {
                            cell.bg(colors.text_accent.opacity(0.09))
                        })
                        .when(selected, |cell| cell.bg(colors.text_accent.opacity(0.14)))
                        .when(selected_cell, |cell| {
                            cell.bg(colors.text_accent.opacity(0.16))
                                .border_1()
                                .border_color(colors.text_accent)
                        })
                        .when_some(marker, |cell, mark| {
                            cell.bg(colors.text_accent.opacity(0.1)).child(
                                Label::new(mark)
                                    .color(Color::Warning)
                                    .size(LabelSize::Small),
                            )
                        })
                        .when_else(
                            inline.is_some(),
                            |cell| cell.children(inline),
                            |cell| cell.child(label.buffer_font(cx).single_line().truncate()),
                        )
                        .when(self.edit.is_none(), |cell| {
                            cell.on_drag(drag, |_, _, _, cx| cx.new(|_| gpui::Empty))
                                .on_click(cx.listener(
                                    move |this, event: &gpui::ClickEvent, window, cx| {
                                        let next = if event.modifiers().shift
                                            && let Some(anchor) =
                                                this.selection.and_then(Selection::anchor)
                                        {
                                            Selection::Rect {
                                                anchor,
                                                head: (row, column),
                                            }
                                        } else {
                                            Selection::Cell(row, column)
                                        };
                                        this.select(next, false, window, cx);
                                        if event.click_count() == 2 && !event.modifiers().shift {
                                            if this.can_edit() {
                                                this.edit_cell(window, cx);
                                            } else {
                                                this.inspect(window, cx);
                                            }
                                        }
                                    },
                                ))
                        }),
                    cx,
                ),
            );
        }
        cells
    }
}
