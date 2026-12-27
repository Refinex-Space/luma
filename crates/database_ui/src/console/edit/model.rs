use super::*;
use anyhow::{Result, ensure};
use database_core::{EditChange, MAX_BYTES};
use std::{collections::BTreeMap, fmt::Write as _};

#[derive(Clone, Default, PartialEq, Eq)]
pub(super) struct Row {
    pub(super) deleted: bool,
    // Missing entries inherit the original value or the INSERT default. An
    // explicit None must remain distinguishable from both and from empty text.
    pub(super) cells: BTreeMap<usize, Option<Arc<str>>>,
}

#[derive(Clone, Default, PartialEq, Eq)]
pub(super) struct Rows(pub(super) BTreeMap<usize, Arc<Row>>);

impl Rows {
    pub(super) fn count(&self, page: &Page) -> usize {
        self.0
            .last_key_value()
            .map_or(page.rows.len(), |(row, _)| (row + 1).max(page.rows.len()))
    }

    pub(super) fn validate_size(&self) -> Result<()> {
        let bytes = self
            .0
            .values()
            .flat_map(|row| row.cells.values())
            .map(|value| {
                value.as_ref().map_or(0, |text| text.len()) + size_of::<(usize, Option<String>)>()
            })
            .sum::<usize>();
        ensure!(
            self.0.len() <= MAX_ROWS && bytes <= MAX_BYTES,
            "Grid changes exceed the size limit."
        );
        Ok(())
    }

    pub(super) fn assign(
        &mut self,
        page: &Page,
        row: usize,
        column: usize,
        value: Option<Arc<str>>,
    ) {
        let change = Arc::make_mut(self.0.entry(row).or_default());
        let original = page.rows.get(row).and_then(|row| row.get(column));
        if original.is_some_and(|old| old.as_deref() == value.as_deref()) {
            change.cells.remove(&column);
            if change.cells.is_empty() && !change.deleted {
                self.0.remove(&row);
            }
        } else {
            change.cells.insert(column, value);
        }
    }

    pub(super) fn remove(&mut self, page: &Page, row: usize) {
        if self.0.remove(&row).is_some() && row >= page.rows.len() {
            let following = self.0.split_off(&row);
            self.0.extend(
                following
                    .into_iter()
                    .map(|(index, value)| (index - 1, value)),
            );
        }
    }

    pub(super) fn toggle_delete(&mut self, page: &Page, row: usize) {
        if row >= page.rows.len() {
            self.remove(page, row);
        } else {
            let change = Arc::make_mut(self.0.entry(row).or_default());
            change.deleted = !change.deleted;
            if !change.deleted && change.cells.is_empty() {
                self.0.remove(&row);
            }
        }
    }

    pub(super) fn batch(&self, page: Arc<Page>) -> Result<EditBatch> {
        let changes = self
            .0
            .iter()
            .map(|(&row, change)| {
                if change.deleted {
                    return EditChange::Delete { row };
                }
                let values = change
                    .cells
                    .iter()
                    .map(|(&column, value)| (column, value.as_deref().map(str::to_owned)))
                    .collect();
                if row >= page.rows.len() {
                    EditChange::Insert { values }
                } else {
                    EditChange::Update { row, values }
                }
            })
            .collect();
        EditBatch::new(page, changes)
    }

    pub(super) fn preview(&self, page: Arc<Page>, first_row: u64) -> Result<(EditBatch, String)> {
        let batch = self.batch(page.clone())?;
        let schema = page
            .edit_schema
            .as_deref()
            .ok_or_else(|| anyhow::anyhow!("Invalid edit"))?;
        let mut text = String::new();
        for (index, (&row, change)) in self.0.iter().enumerate() {
            let original = page.rows.get(row);
            let action = if change.deleted {
                "DELETE"
            } else if original.is_some() {
                "UPDATE"
            } else {
                "INSERT"
            };
            writeln!(
                text,
                "#{}  {action}  {}",
                first_row.saturating_add(row as u64),
                serde_json::to_string(batch.object())?
            )?;
            for (column, name) in page.columns.iter().enumerate() {
                let old = original.and_then(|row| row.get(column));
                let new = change.cells.get(&column);
                let primary = schema.primary(column);
                if new.is_none() && !change.deleted && !primary && original.is_some() {
                    continue;
                }
                let key = if primary { "PK " } else { "" };
                let name = serde_json::to_string(name)?;
                let before = match old {
                    Some(value) => display(value.as_deref())?,
                    None => "—".into(),
                };
                let after = if change.deleted {
                    "—".into()
                } else if let Some(value) = new {
                    display(value.as_deref())?
                } else if original.is_some() {
                    before.clone()
                } else {
                    "DEFAULT".into()
                };
                writeln!(text, "  {key}{name}  {before} → {after}")?;
            }
            for statement in batch.statements(index)? {
                writeln!(text, "\n{};", statement.sql)?;
                for (index, value) in statement.parameters.iter().enumerate() {
                    writeln!(text, "  [{}] {}", index + 1, display(value.as_deref())?)?;
                }
            }
            text.push('\n');
            // SQL predicates repeat names for every row and quoting expands control
            // characters. Never silently truncate what the user is approving.
            ensure!(
                text.len() <= MAX_BYTES * 16,
                "Review is too large. Stage fewer rows."
            );
        }
        Ok((batch, text))
    }

    pub(super) fn compare(
        &self,
        page: &Page,
        fresh: &Page,
        unknown: bool,
    ) -> Result<(Option<Self>, String)> {
        ensure!(
            page.can_rebase_onto(fresh),
            "Row changed. Refresh before editing again."
        );
        let schema = page
            .edit_schema
            .as_deref()
            .ok_or_else(|| anyhow::anyhow!("Invalid edit"))?;
        let key = |cells: &Vec<Option<String>>| {
            cells
                .iter()
                .enumerate()
                .filter(|(column, _)| schema.primary(*column))
                .map(|(_, cell)| cell.clone())
                .collect::<Vec<_>>()
        };
        let current = fresh
            .rows
            .iter()
            .enumerate()
            .map(|(index, row)| (key(row), index))
            .collect::<BTreeMap<_, _>>();
        ensure!(
            current.len() == fresh.rows.len(),
            "Row changed. Refresh before editing again."
        );
        let mut next = Rows::default();
        let mut text = String::new();
        let mut matched = true;
        for (&index, change) in &self.0 {
            if let Some(original) = page.rows.get(index) {
                let identity = key(original);
                writeln!(text, "PK {}", serde_json::to_string(&identity)?)?;
                let Some(&row) = current.get(&identity) else {
                    matched = false;
                    writeln!(
                        text,
                        "{}\n",
                        t("Original key not found on the reloaded page.")
                    )?;
                    continue;
                };
                let latest = fresh
                    .rows
                    .get(row)
                    .ok_or_else(|| anyhow::anyhow!("Invalid edit"))?;
                for (column, (before, actual)) in original.iter().zip(latest).enumerate() {
                    if before != actual || change.cells.contains_key(&column) || change.deleted {
                        let name = page
                            .columns
                            .get(column)
                            .ok_or_else(|| anyhow::anyhow!("Invalid edit"))?;
                        let draft = if change.deleted {
                            "DELETE".into()
                        } else if let Some(value) = change.cells.get(&column) {
                            display(value.as_deref())?
                        } else {
                            "—".into()
                        };
                        writeln!(
                            text,
                            "  {}  {} → {}   ·   {}",
                            serde_json::to_string(name)?,
                            display(before.as_deref())?,
                            display(actual.as_deref())?,
                            draft
                        )?;
                    }
                }
                for (&column, value) in &change.cells {
                    next.assign(fresh, row, column, value.clone());
                }
                if change.deleted {
                    next.toggle_delete(fresh, row);
                }
            } else {
                writeln!(text, "INSERT")?;
                for (&column, value) in &change.cells {
                    let name = page
                        .columns
                        .get(column)
                        .ok_or_else(|| anyhow::anyhow!("Invalid edit"))?;
                    writeln!(
                        text,
                        "  {}  {}",
                        serde_json::to_string(name)?,
                        display(value.as_deref())?
                    )?;
                }
                next.0.insert(next.count(fresh), change.clone());
            }
            text.push('\n');
        }
        if unknown {
            writeln!(
                text,
                "{}\n{}",
                t("Reloaded page"),
                serde_json::to_string(&fresh.columns)?
            )?;
            for row in &fresh.rows {
                writeln!(text, "{}", serde_json::to_string(row)?)?;
            }
        }
        Ok(((!unknown && matched).then_some(next), text))
    }
}

fn display(value: Option<&str>) -> Result<String> {
    match value {
        Some(text) => Ok(serde_json::to_string(text)?),
        None => Ok("NULL".to_owned()),
    }
}

#[derive(serde::Deserialize)]
struct Clipboard {
    columns: Vec<String>,
    rows: Vec<Vec<Option<String>>>,
}

impl Clipboard {
    fn parse(text: &str, page: &Page) -> Result<Self> {
        ensure!(
            text.len() <= MAX_BYTES,
            "Grid changes exceed the size limit."
        );
        if text.trim_start().starts_with('{')
            && let Ok(grid) = serde_json::from_str::<Self>(text)
        {
            return Ok(grid);
        }
        let delimiter = if !text.contains('\t') && text.contains(',') {
            b','
        } else {
            b'\t'
        };
        let mut reader = csv::ReaderBuilder::new()
            .delimiter(delimiter)
            .has_headers(false)
            .from_reader(text.as_bytes());
        let mut rows = Vec::new();
        for record in reader.records() {
            let record = record
                .map_err(|_| anyhow::anyhow!("Check the clipboard delimiter and column count."))?;
            ensure!(
                rows.len() <= MAX_ROWS && record.len() <= page.columns.len(),
                "Check the clipboard delimiter and column count."
            );
            rows.push(
                record
                    .iter()
                    .map(|value| (value != "\\N").then(|| value.to_owned()))
                    .collect::<Vec<_>>(),
            );
        }
        let columns = if rows.len() > 1
            && rows.first().is_some_and(|header| {
                header.iter().all(|name| {
                    name.as_ref()
                        .is_some_and(|value| page.columns.contains(value))
                })
            }) {
            rows.remove(0).into_iter().flatten().collect()
        } else {
            Vec::new()
        };
        Ok(Self { columns, rows })
    }
}

pub(super) fn paste(
    page: &Page,
    mut next: Rows,
    start: usize,
    first_row: u64,
    columns: &[usize],
    column: usize,
    text: &str,
) -> Result<(Option<Rows>, String)> {
    let schema = page
        .edit_schema
        .as_deref()
        .ok_or_else(|| anyhow::anyhow!("Invalid edit"))?;
    let grid = Clipboard::parse(text, page)?;
    let missing = || anyhow::anyhow!("Check the clipboard delimiter and column count.");
    let width = grid.rows.first().ok_or_else(missing)?.len();
    ensure!(
        width > 0 && grid.rows.len() <= MAX_ROWS && start <= next.count(page),
        "Check the clipboard delimiter and column count."
    );
    let targets = if grid.columns.is_empty() {
        let from = columns
            .iter()
            .position(|&index| index == column)
            .ok_or_else(missing)?;
        columns
            .get(from..from + width)
            .ok_or_else(missing)?
            .to_vec()
    } else {
        let mut ids = Vec::new();
        for name in grid.columns {
            let index = columns
                .iter()
                .find(|&&index| page.columns.get(index) == Some(&name))
                .copied()
                .ok_or_else(missing)?;
            ensure!(
                !ids.contains(&index),
                "Check the clipboard delimiter and column count."
            );
            ids.push(index);
        }
        ids
    };
    ensure!(
        width == targets.len(),
        "Check the clipboard delimiter and column count."
    );
    let mut preview = String::new();
    let mut failed = false;
    for (offset, cells) in grid.rows.iter().enumerate() {
        let row = start + offset;
        ensure!(
            cells.len() == width && !next.0.get(&row).is_some_and(|row| row.deleted),
            "Check the clipboard delimiter and column count."
        );
        let action = if row >= page.rows.len() {
            "INSERT"
        } else {
            "UPDATE"
        };
        if row >= next.count(page) {
            ensure!(
                page.next.is_none(),
                "Paste runs past this page. Add new rows explicitly."
            );
            next.0.insert(row, Arc::default());
        }
        writeln!(
            preview,
            "{} {} → {action} #{}",
            t("Clipboard row"),
            offset + 1,
            first_row.saturating_add(row as u64)
        )?;
        for (source, (&target, value)) in targets.iter().zip(cells).enumerate() {
            let name = page.columns.get(target).ok_or_else(missing)?;
            let declaration = schema.column_type(target).ok_or_else(missing)?;
            let valid = schema.accepts(target, value.as_deref());
            let old = if let Some(value) = next.0.get(&row).and_then(|row| row.cells.get(&target)) {
                display(value.as_deref())?
            } else if let Some(value) = page.rows.get(row).and_then(|cells| cells.get(target)) {
                display(value.as_deref())?
            } else {
                "DEFAULT".into()
            };
            writeln!(
                preview,
                "  [{}] → {} · {declaration}   {old} → {}  {}",
                source + 1,
                serde_json::to_string(name)?,
                display(value.as_deref())?,
                if valid { "" } else { t("Invalid value") }
            )?;
            failed |= !valid;
            if valid {
                next.assign(page, row, target, value.as_deref().map(Arc::from));
            }
        }
        ensure!(
            preview.len() <= MAX_BYTES * 16,
            "Review is too large. Stage fewer rows."
        );
    }
    next.validate_size()?;
    Ok(((!failed).then_some(next), preview))
}
