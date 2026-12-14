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

pub(super) struct Batch {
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
        let record = record.map_err(|_| anyhow::anyhow!("Invalid CSV row"))?;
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
    ensure!(
        source.risk(&Operation::Query(statement.clone()))? == Risk::Write,
        "Invalid import statement"
    );
    Ok((statement, values.len()))
}

fn from_file(source: &Source, table: &Table, path: &Path) -> Result<(String, usize)> {
    ensure!(path.is_file(), "Select a regular file up to 16 KiB");
    let file = File::open(path).map_err(|_| anyhow::anyhow!("Cannot open import file"))?;
    let info = file
        .metadata()
        .map_err(|_| anyhow::anyhow!("Cannot open import file"))?;
    ensure!(
        info.is_file() && info.len() <= MAX_CELL as u64,
        "Select a regular file up to 16 KiB"
    );
    let mut text = String::new();
    file.take(MAX_CELL as u64 + 1)
        .read_to_string(&mut text)
        .map_err(|_| anyhow::anyhow!("Expected a UTF-8 file"))?;
    ensure!(text.len() <= MAX_CELL, "Select a regular file up to 16 KiB");
    let text = text.trim_start_matches('\u{feff}');
    let rows = match path.extension().and_then(|part| part.to_str()) {
        Some(ext) if ext.eq_ignore_ascii_case("csv") => parse_csv(text)?,
        Some(ext) if ext.eq_ignore_ascii_case("json") => parse_json(text)?,
        _ => bail!("Choose a CSV or JSON file"),
    };
    prepare(source, table, rows)
}

impl SchemaView {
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
        self.task = Some(cx.spawn_in(window, async move |this, cx| {
            let result: Result<Option<Batch>> = async {
                let Some(paths) = dialog.await?? else {
                    return Ok(None);
                };
                let Some(file) = paths.into_iter().next() else {
                    return Ok(None);
                };
                let target = target?;
                let expected = target.describe(name.clone(), cx).await?;
                let table = Table::parse(name.clone(), expected.clone())?;
                let source = target.source.clone();
                let (statement, count) = cx
                    .background_spawn(async move { from_file(&source, &table, &file) })
                    .await?;
                cx.update(|_, cx| target.check(cx))??;
                Ok(Some(Batch {
                    target,
                    object: name,
                    expected,
                    statement,
                    count,
                }))
            }
            .await;
            this.update_in(cx, |this, window, cx| {
                this.task = None;
                match result {
                    Ok(Some(batch)) => {
                        this.status = Some(format!(
                            "{} · {} {}",
                            t("Import preview"),
                            batch.count,
                            t("rows")
                        ));
                        this.preview = Some(preview(batch.statement.clone(), window, cx));
                        this.batch = Some(batch);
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
        let Some(batch) = self.batch.take() else {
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
            batch.statement,
            batch.object,
            batch.expected,
            count,
            window,
            cx,
        );
        self.task = Some(cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                this.task = None;
                this.status = None;
                match result {
                    Ok(page) if page.affected == count => {
                        this.status = Some(format!("{} · {count}", t("Rows imported")));
                        this.preview = None;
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
            .when(self.batch.is_some(), |bar| {
                bar.child(
                    Button::new("apply-import", t("Review import"))
                        .style(ButtonStyle::Filled)
                        .on_click(cx.listener(|this, _, window, cx| this.submit(window, cx))),
                )
            })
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
        table.has_trigger = true;
        assert!(prepare(&source, &table, parse_csv("title\nbook")?).is_err());
        Ok(())
    }
}
