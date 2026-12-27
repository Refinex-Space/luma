use super::{BoundSource, SchemaView, Table, preview};
use crate::DatabasePanel;
use anyhow::{Context as _, Result, bail, ensure};
use database_core::{Engine, MAX_CELL, Operation, Risk, Source};
use gpui::PathPromptOptions;
use serde::{
    Deserialize,
    de::{Error as _, MapAccess, Visitor},
};
use serde_json::value::RawValue;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::File,
    io::Read as _,
    path::Path,
};
use ui::{ContextMenu, PopoverMenu, prelude::*, t};
use util::ResultExt as _;

const MAX_FILE_BYTES: usize = 1024 * 1024;
const MAX_FILE_ROWS: usize = 10_000;

#[derive(Clone, Debug, PartialEq, Eq)]
enum Destination {
    Unmapped,
    Skip,
    Column(String),
}

pub(super) struct Batch {
    data: Rows,
    table: Table,
    mapping: Vec<Destination>,
    offset: usize,
    target: BoundSource,
    statement: String,
    object: String,
    expected: database_core::Page,
    count: usize,
}

fn quoted(text: &str) -> Result<String> {
    ensure!(
        !text
            .chars()
            .any(|ch| ch.is_control()
                || matches!(ch, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')),
        "Control characters are not supported in imports"
    );
    Ok(format!("'{}'", text.replace('\'', "''")))
}

fn identifier(name: &str, engine: Engine) -> Result<String> {
    ensure!(
        !name.is_empty() && name.chars().all(|ch| ch.is_alphanumeric() || ch == '_'),
        "Use simple table and column names for imports"
    );
    let delimiter = if matches!(engine, Engine::Mysql | Engine::Mariadb) {
        '`'
    } else {
        '"'
    };
    Ok(format!("{delimiter}{name}{delimiter}"))
}

struct JsonRow(BTreeMap<String, Box<RawValue>>);

impl<'de> Deserialize<'de> for JsonRow {
    fn deserialize<D: serde::Deserializer<'de>>(decoder: D) -> std::result::Result<Self, D::Error> {
        struct Row;
        impl<'de> Visitor<'de> for Row {
            type Value = JsonRow;
            fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
                formatter.write_str("an object with distinct keys")
            }
            fn visit_map<M: MapAccess<'de>>(
                self,
                mut map: M,
            ) -> std::result::Result<Self::Value, M::Error> {
                let mut values = BTreeMap::new();
                while let Some((name, value)) = map.next_entry()? {
                    if values.insert(name, value).is_some() {
                        return Err(M::Error::custom("Duplicate JSON key"));
                    }
                }
                Ok(JsonRow(values))
            }
        }
        decoder.deserialize_map(Row)
    }
}

struct Rows {
    columns: Vec<String>,
    values: Vec<Vec<String>>,
}

fn parse_json(text: &str) -> Result<Rows> {
    let records: Vec<JsonRow> = serde_json::from_str(text)
        .map_err(|_| anyhow::anyhow!("Expected a JSON array of objects with distinct keys"))?;
    let columns: Vec<_> = records
        .first()
        .context("No data rows")?
        .0
        .keys()
        .cloned()
        .collect();
    ensure!(
        records.len() <= MAX_FILE_ROWS && columns.len() <= 64,
        "Import up to 10000 rows with 64 columns"
    );
    let mut values = Vec::new();
    for JsonRow(row) in records {
        ensure!(
            row.keys().eq(columns.iter()),
            "Every row must have the same columns"
        );
        let mut cells = Vec::new();
        for value in row.into_values() {
            let raw = value.get();
            let cell = match raw {
                "null" => "NULL".into(),
                "true" => "TRUE".into(),
                "false" => "FALSE".into(),
                value if value.starts_with('"') => quoted(&serde_json::from_str::<String>(value)?)?,
                value if value.starts_with(['[', '{']) => {
                    bail!("Nested JSON objects are not supported for imports")
                }
                // RawValue is already a validated JSON number. Converting through f64 loses digits.
                number => number.into(),
            };
            cells.push(cell);
        }
        values.push(cells);
    }
    Ok(Rows { columns, values })
}

fn parse_csv(text: &str) -> Result<Rows> {
    let mut reader = csv::Reader::from_reader(text.as_bytes());
    let columns = reader
        .headers()
        .map_err(|_| anyhow::anyhow!("Invalid CSV header"))?
        .iter()
        .map(str::to_owned)
        .collect();
    let mut values = Vec::new();
    for record in reader.records() {
        ensure!(
            values.len() < MAX_FILE_ROWS,
            "Import up to 10000 rows with 64 columns"
        );
        let record = record.map_err(|_| anyhow::anyhow!("Invalid CSV row"))?;
        ensure!(
            record.len() <= 64,
            "Import up to 10000 rows with 64 columns"
        );
        values.push(record.iter().map(quoted).collect::<Result<Vec<_>>>()?);
    }
    Ok(Rows { columns, values })
}

fn prepare(source: &Source, table: &Table, rows: Rows) -> Result<(String, usize)> {
    ensure!(
        !source.production && !source.read_only,
        "This data source is read-only"
    );
    ensure!(
        !table.has_trigger,
        "Import is disabled for tables with triggers"
    );
    match source.engine {
        Engine::Mysql | Engine::Mariadb => ensure!(
            table
                .engine
                .as_deref()
                .is_some_and(|name| name.eq_ignore_ascii_case("InnoDB")),
            "Import requires an InnoDB table"
        ),
        Engine::Sqlite => {
            let sql = table
                .sqlite_table
                .as_ref()
                .context("Table metadata is incomplete")?
                .to_uppercase();
            ensure!(
                sql.starts_with("CREATE TABLE") && !sql.contains("CONFLICT"),
                "Import requires a regular SQLite table without conflict overrides"
            );
        }
        Engine::Postgres => {}
        _ => bail!("Import requires a SQL data source"),
    }
    ensure!(
        (1..=100).contains(&rows.values.len()) && (1..=64).contains(&rows.columns.len()),
        "Import 1–100 rows with up to 64 columns"
    );
    let mut seen = BTreeSet::new();
    let mut names = Vec::new();
    for name in rows.columns {
        ensure!(
            table.columns.iter().any(|(column, _)| *column == name) && seen.insert(name.clone()),
            "Unknown or duplicate import column"
        );
        names.push(identifier(&name, source.engine)?);
    }
    let values = rows
        .values
        .iter()
        .map(|row| format!("({})", row.join(", ")))
        .collect::<Vec<_>>();
    let statement = format!(
        "INSERT INTO {} ({}) VALUES\n{}",
        identifier(&table.name, source.engine)?,
        names.join(", "),
        values.join(",\n")
    );
    ensure!(
        statement.len() <= MAX_CELL,
        "Import statement exceeds 16 KiB"
    );
    // Keep import validation independent of quoting accepted in a console.
    ensure!(!statement.contains(';'), "Invalid import statement");
    ensure!(
        source.risk(&Operation::Query(statement.clone()))? == Risk::Write,
        "Invalid import statement"
    );
    Ok((statement, values.len()))
}

fn from_file(path: &Path) -> Result<Rows> {
    ensure!(path.is_file(), "Choose a regular UTF-8 file up to 1 MiB");
    let file = File::open(path).map_err(|_| anyhow::anyhow!("Cannot open import file"))?;
    let info = file
        .metadata()
        .map_err(|_| anyhow::anyhow!("Cannot open import file"))?;
    ensure!(
        info.is_file() && info.len() <= MAX_FILE_BYTES as u64,
        "Choose a regular UTF-8 file up to 1 MiB"
    );
    let mut text = String::new();
    file.take(MAX_FILE_BYTES as u64 + 1)
        .read_to_string(&mut text)
        .map_err(|_| anyhow::anyhow!("Expected a UTF-8 file"))?;
    ensure!(
        text.len() <= MAX_FILE_BYTES,
        "Choose a regular UTF-8 file up to 1 MiB"
    );
    let text = text.trim_start_matches('\u{feff}');
    let rows = match path.extension().and_then(|part| part.to_str()) {
        Some(ext) if ext.eq_ignore_ascii_case("csv") => parse_csv(text)?,
        Some(ext) if ext.eq_ignore_ascii_case("json") => parse_json(text)?,
        _ => bail!("Choose a CSV or JSON file"),
    };
    let mut seen = BTreeSet::new();
    ensure!(
        !rows.values.is_empty() && !rows.columns.is_empty() && rows.columns.len() <= 64,
        "Import up to 10000 rows with 64 columns"
    );
    ensure!(
        rows.columns.iter().all(|key| !key.trim().is_empty()
            && key.len() <= 512
            && !key.chars().any(char::is_control)
            && seen.insert(key)),
        "Unknown or duplicate import column"
    );
    Ok(rows)
}

impl Batch {
    fn map_by_name(rows: &Rows, table: &Table) -> Vec<Destination> {
        rows.columns
            .iter()
            .map(|name| {
                if table.columns.iter().any(|(column, _)| column == name) {
                    Destination::Column(name.clone())
                } else {
                    Destination::Unmapped
                }
            })
            .collect()
    }

    fn rebuild(&mut self) -> Result<()> {
        self.count = 0;
        self.statement.clear();
        let (statement, count) =
            self.data
                .statement(&self.target.source, &self.table, &self.mapping, self.offset)?;
        self.statement = statement;
        self.count = count;
        Ok(())
    }
}

impl Rows {
    fn statement(
        &self,
        source: &Source,
        table: &Table,
        mapping: &[Destination],
        offset: usize,
    ) -> Result<(String, usize)> {
        ensure!(
            mapping.len() == self.columns.len() && !mapping.contains(&Destination::Unmapped),
            "Map or skip each source column"
        );
        let selected = mapping
            .iter()
            .enumerate()
            .filter_map(|(i, d)| match d {
                Destination::Column(name) => Some((i, name)),
                _ => None,
            })
            .collect::<Vec<_>>();
        ensure!(!selected.is_empty(), "Select at least one column");
        let columns = selected
            .iter()
            .map(|(_, name)| (*name).clone())
            .collect::<Vec<_>>();
        let mut values = Vec::new();
        let mut bytes =
            32 + table.name.len() + columns.iter().map(|name| name.len() + 4).sum::<usize>();
        for row in self.values.iter().skip(offset).take(100) {
            let fields = selected
                .iter()
                .map(|(index, _)| row.get(*index).cloned().context("Invalid CSV row"))
                .collect::<Result<Vec<_>>>()?;
            bytes += fields.iter().map(|field| field.len() + 2).sum::<usize>() + 4;
            if bytes > MAX_CELL && !values.is_empty() {
                break;
            }
            values.push(fields);
        }
        prepare(source, table, Rows { columns, values })
    }
}

impl SchemaView {
    fn review_mapping(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.preview = None;
        self.status = None;
        let Some(batch) = &mut self.batch else { return };
        match batch.rebuild() {
            Ok(()) => {
                self.error = None;
                let total = batch.data.values.len();
                self.status = Some(format!(
                    "{} · {}–{} / {} {}",
                    t("Import preview"),
                    batch.offset + 1,
                    batch.offset + batch.count,
                    total,
                    t("rows")
                ));
                self.preview = Some(preview(batch.statement.clone(), window, cx));
            }
            Err(error) => self.error = Some(t(&error.to_string()).to_owned()),
        }
        cx.notify();
    }

    pub(super) fn mapping(&self, cx: &Context<Self>) -> Option<gpui::AnyElement> {
        let batch = self.batch.as_ref()?;
        let mut names = v_flex()
            .id("import-fields")
            .max_h(rems(10.))
            .overflow_y_scroll()
            .gap_1();
        let disabled = batch.offset > 0;
        for (index, (name, target)) in batch.data.columns.iter().zip(&batch.mapping).enumerate() {
            let label = match target {
                Destination::Column(name) => name.clone(),
                Destination::Skip => t("Skip column").to_owned(),
                Destination::Unmapped => t("Select column").to_owned(),
            };
            let view = cx.weak_entity();
            let choices = batch.table.columns.clone();
            let sample = batch
                .data
                .values
                .get(batch.offset)
                .and_then(|row| row.get(index))
                .cloned()
                .unwrap_or_default();
            names = names.child(
                h_flex()
                    .w_full()
                    .gap_2()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(Label::new(name.clone()).single_line().truncate()),
                    )
                    .child(
                        Icon::new(IconName::ArrowRight)
                            .size(IconSize::Small)
                            .color(Color::Muted),
                    )
                    .child(
                        div().flex_1().min_w_0().child(
                            PopoverMenu::new(("column-destination", index))
                                .trigger(
                                    Button::new(("column-choice", index), label)
                                        .disabled(disabled)
                                        .label_size(LabelSize::Small)
                                        .end_icon(Icon::new(IconName::ChevronDown)),
                                )
                                .menu(move |window, cx| {
                                    Some(ContextMenu::build(window, cx, |mut menu, _, _| {
                                        let change = |target: Destination| {
                                            let view = view.clone();
                                            move |window: &mut Window, cx: &mut App| {
                                                view.update(cx, |this, cx| {
                                                    if let Some(batch) = &mut this.batch
                                                        && batch.offset == 0
                                                        && let Some(mapping) =
                                                            batch.mapping.get_mut(index)
                                                    {
                                                        *mapping = target.clone();
                                                        this.review_mapping(window, cx);
                                                    }
                                                })
                                                .log_err();
                                            }
                                        };
                                        menu = menu
                                            .entry(
                                                t("Skip column"),
                                                None,
                                                change(Destination::Skip),
                                            )
                                            .separator();
                                        for (name, kind) in &choices {
                                            menu = menu.entry(
                                                format!("{name} · {kind}"),
                                                None,
                                                change(Destination::Column(name.clone())),
                                            );
                                        }
                                        menu
                                    }))
                                }),
                        ),
                    )
                    .child(
                        div().flex_1().min_w_0().child(
                            Label::new(sample)
                                .single_line()
                                .truncate()
                                .size(LabelSize::Small)
                                .color(Color::Muted),
                        ),
                    ),
            );
        }
        Some(
            v_flex()
                .flex_none()
                .px_3()
                .py_2()
                .gap_1()
                .border_b_1()
                .border_color(cx.theme().colors().border)
                .child(
                    h_flex().w_full().gap_2().children(
                        [t("File column"), t("Table column"), t("Sample value")]
                            .into_iter()
                            .map(|label| {
                                div().flex_1().child(
                                    Label::new(label).size(LabelSize::Small).color(Color::Muted),
                                )
                            }),
                    ),
                )
                .child(names)
                .when(batch.data.values.len() > batch.count, |view| {
                    view.child(
                        Label::new(t(
                            "Review each batch separately. Completed batches remain committed.",
                        ))
                        .size(LabelSize::Small)
                        .color(Color::Warning),
                    )
                })
                .into_any_element(),
        )
    }

    pub(super) fn choose_file(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(name) = self.selected.clone() else {
            return;
        };
        if self.task.is_some() {
            return;
        }
        let target = BoundSource::new(self.panel.clone(), self.source.clone(), cx);
        self.batch = None;
        self.preview = None;
        self.error = None;
        self.status = None;
        let dialog = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some(t("Choose a CSV or JSON file").into()),
        });
        self.read_import(
            target,
            name,
            async move { Ok(dialog.await??.and_then(|paths| paths.into_iter().next())) },
            window,
            cx,
        );
    }

    fn read_import(
        &mut self,
        target: Result<BoundSource>,
        name: String,
        file: impl std::future::Future<Output = Result<Option<std::path::PathBuf>>> + 'static,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.task = Some(cx.spawn_in(window, async move |this, cx| {
            let result: Result<Option<Batch>> = async {
                let Some(file) = file.await? else {
                    return Ok(None);
                };
                let target = target?;
                let expected = target.describe(name.clone(), cx).await?;
                let table = Table::parse(name.clone(), expected.clone())?;
                let data = cx.background_spawn(async move { from_file(&file) }).await?;
                cx.update(|_, cx| target.check(cx))??;
                let mapping = Batch::map_by_name(&data, &table);
                Ok(Some(Batch {
                    target,
                    data,
                    table,
                    mapping,
                    offset: 0,
                    object: name,
                    expected,
                    statement: String::new(),
                    count: 0,
                }))
            }
            .await;
            this.update_in(cx, |this, window, cx| {
                this.task = None;
                match result {
                    Ok(Some(batch)) => {
                        this.batch = Some(batch);
                        this.review_mapping(window, cx);
                    }
                    Ok(None) => {}
                    Err(error) => this.error = Some(t(&error.to_string()).to_owned()),
                }
                cx.notify();
            })
            .log_err();
        }));
        cx.notify();
    }

    pub(super) fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.task.is_some() {
            return;
        }
        if self
            .batch
            .as_ref()
            .is_none_or(|batch| batch.statement.is_empty())
        {
            return;
        }
        let Some(mut batch) = self.batch.take() else {
            return;
        };
        self.error = None;
        if let Err(error) = batch.target.check(cx) {
            self.error = Some(t(&error.to_string()).into());
            cx.notify();
            return;
        }
        let count = batch.count as u64;
        let task = DatabasePanel::run_import(
            self.panel.clone(),
            self.source.clone(),
            batch.statement.clone(),
            batch.object.clone(),
            batch.expected.clone(),
            count,
            window,
            cx,
        );
        self.task = Some(cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            this.update_in(cx, |this, window, cx| {
                this.task = None;
                this.status = (batch.offset > 0)
                    .then(|| format!("{} · {}", t("Rows imported"), batch.offset));
                match result {
                    Ok(page) if page.affected == count => {
                        batch.offset += batch.count;
                        this.preview = None;
                        if batch.offset < batch.data.values.len() {
                            this.batch = Some(batch);
                            this.review_mapping(window, cx);
                        } else {
                            this.status =
                                Some(format!("{} · {}", t("Rows imported"), batch.offset));
                        }
                    }
                    Ok(page) => {
                        this.error = Some(format!(
                            "{} · {} / {count}",
                            t("Unexpected row count. Check the table before retrying"),
                            page.affected
                        ))
                    }
                    Err(error) => this.error = Some(t(&error.to_string()).to_owned()),
                }
                cx.notify();
            })
            .log_err();
        }));
        cx.notify();
    }

    pub(super) fn import_controls(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let tables = self.tables.clone();
        let view = cx.weak_entity();
        let busy = self.task.is_some();
        let label = self
            .selected
            .clone()
            .unwrap_or_else(|| t("Select table").to_owned());
        h_flex()
            .flex_wrap()
            .gap_1()
            .child(
                PopoverMenu::new("import-target")
                    .trigger(
                        Button::new("select-table", label)
                            .disabled(tables.is_empty() || busy)
                            .end_icon(Icon::new(IconName::ChevronDown)),
                    )
                    .menu(move |window, cx| {
                        Some(ContextMenu::build(window, cx, |mut menu, _, _| {
                            if tables.len() <= 60 {
                                return table_choices(menu, &view, &tables);
                            }
                            for chunk in tables.chunks(60) {
                                let (Some(first), Some(last)) = (chunk.first(), chunk.last())
                                else {
                                    continue;
                                };
                                let view = view.clone();
                                let choices = chunk.to_vec();
                                menu = menu
                                    .submenu(format!("{first} … {last}"), move |menu, _, _| {
                                        table_choices(menu, &view, &choices)
                                    });
                            }
                            menu
                        }))
                    }),
            )
            .child(
                Button::new("import-file", t("Choose CSV or JSON"))
                    .start_icon(Icon::new(IconName::FolderOpen))
                    .disabled(
                        self.selected.is_none()
                            || busy
                            || self.source.production
                            || self.source.read_only,
                    )
                    .on_click(cx.listener(|this, _, window, cx| this.choose_file(window, cx))),
            )
            .when(
                self.batch
                    .as_ref()
                    .is_some_and(|batch| !batch.statement.is_empty()),
                |bar| {
                    bar.child(
                        Button::new("apply-import", t("Review import"))
                            .style(ButtonStyle::Filled)
                            .on_click(cx.listener(|this, _, window, cx| this.submit(window, cx))),
                    )
                },
            )
    }
}

fn table_choices(
    mut menu: ContextMenu,
    view: &gpui::WeakEntity<SchemaView>,
    tables: &[String],
) -> ContextMenu {
    for name in tables {
        let view = view.clone();
        let name = name.clone();
        menu = menu.entry(name.clone(), None, move |_, cx| {
            view.update(cx, |this, cx| {
                this.selected = Some(name.clone());
                this.error = None;
                this.batch = None;
                this.preview = None;
                this.status = None;
                cx.notify();
            })
            .log_err();
        });
    }
    menu
}

#[cfg(all(test, target_os = "macos"))]
pub(crate) fn visual_import(
    panel: &gpui::Entity<DatabasePanel>,
    source: &Source,
    workspace: &gpui::Entity<workspace::Workspace>,
    cx: &mut gpui::HeadlessAppContext,
    handle: gpui::AnyWindowHandle,
    output: &Path,
) -> Result<()> {
    use crate::search::visual::{capture, pump};
    let dir = tempfile::tempdir()?;
    let file = dir.path().join("orders.csv");
    std::fs::write(&file, "id,customer_id,total\n101,25,39.90\n102,26,90.00")?;
    cx.update_window(handle, |_, window, cx| {
        super::open_with_table(
            panel.clone(),
            source.clone(),
            super::Mode::Import,
            Some("orders".into()),
            window,
            cx,
        );
    })?;
    pump(cx, |cx| {
        workspace
            .read(cx)
            .active_item_as::<SchemaView>(cx)
            .is_some_and(|view| view.read(cx).task.is_none())
    })?;
    let view = workspace
        .read_with(&*cx, |workspace, cx| {
            workspace.active_item_as::<SchemaView>(cx)
        })
        .context("Missing import wizard")?;
    cx.update_window(handle, |_, window, cx| {
        view.update(cx, |view, cx| {
            let target = BoundSource::new(panel.clone(), source.clone(), cx);
            view.read_import(
                target,
                "orders".into(),
                async move { Ok(Some(file)) },
                window,
                cx,
            );
        })
    })?;
    pump(cx, |cx| view.read(cx).task.is_none())?;
    ensure!(
        view.read_with(&*cx, |view, _| view.preview.is_some()),
        "Missing import preview"
    );
    capture(cx, handle, output, "import-wizard")
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    #[test]
    fn imports_only_valid_distinct_columns_and_preserves_scalar_values() -> Result<()> {
        let source = Source {
            route: Default::default(),
            engine: Engine::Sqlite,
            id: Uuid::new_v4(),
            name: "Test".into(),
            host: String::new(),
            port: 0,
            user: String::new(),
            database: std::env::temp_dir()
                .join("database.sqlite")
                .to_string_lossy()
                .into_owned(),
            tls: false.into(),
            ca_cert: String::new(),
            production: false,
            read_only: false,
        };
        let mut table = Table {
            name: "books".into(),
            columns: vec![("id".into(), "INT".into()), ("title".into(), "TEXT".into())],
            sqlite_table: Some("CREATE TABLE books(id INTEGER PRIMARY KEY, title TEXT)".into()),
            ..Default::default()
        };
        let csv = parse_csv("id,title\n1,\"O'Reilly, Rust\"\n2,")?;
        let (text, count) = prepare(&source, &table, csv)?;
        assert_eq!(count, 2);
        assert!(text.contains("O''Reilly, Rust"));
        assert!(text.contains("('2', '')"));
        let json = parse_json(r#"[{"id":123456789012345678.90123,"title":null}]"#)?;
        let (text, _) = prepare(&source, &table, json)?;
        assert!(text.contains("(123456789012345678.90123, NULL)"));
        assert!(parse_json(r#"[{"id":1,"id":2}]"#).is_err());
        assert!(parse_json(r#"[{"id":1},{"title":"other"}]"#).is_err());
        assert!(parse_json(r#"[{"id":{}}]"#).is_err());
        for text in [
            "id,id\n1,2",
            "other\n3",
            "title\nunsafe; DROP TABLE books",
            "title\nuntrusted\\value",
        ] {
            assert!(prepare(&source, &table, parse_csv(text)?).is_err());
        }
        let renamed = parse_csv("code,unused,book\n1,secret,one")?;
        assert!(
            renamed
                .statement(&source, &table, &Batch::map_by_name(&renamed, &table), 0)
                .is_err()
        );
        let mapping = vec![
            Destination::Column("id".into()),
            Destination::Skip,
            Destination::Column("title".into()),
        ];
        let (sql, _) = renamed.statement(&source, &table, &mapping, 0)?;
        assert!(!sql.contains("secret") && sql.contains("one"));
        let many = Rows {
            columns: renamed.columns,
            values: vec![vec!["1".into(), "2".into(), "3".into()]; 103],
        };
        assert_eq!(many.statement(&source, &table, &mapping, 0)?.1, 100);
        assert_eq!(many.statement(&source, &table, &mapping, 100)?.1, 3);
        table.has_trigger = true;
        assert!(prepare(&source, &table, parse_csv("title\nbook")?).is_err());
        Ok(())
    }
}
