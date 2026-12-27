mod stream;
pub(super) use stream::Progress;
#[cfg(test)]
pub(crate) use stream::test_export;
pub(super) use stream::{new_file, persist_new};

use super::*;
use gpui::{DismissEvent, WeakEntity};
use serde_json::value::RawValue;
use sqlparser::{
    ast::{
        Expr, Ident, SelectItem, SelectItemQualifiedWildcardKind, SetExpr, Statement, TableFactor,
    },
    dialect::{Dialect, MySqlDialect, PostgreSqlDialect, SQLiteDialect},
    parser::Parser,
};
use std::{collections::HashSet, io::Write as _, path::Path};
use ui::{ContextMenu, PopoverMenu, t};

type TransferResult<T> = Result<T, &'static str>;

enum Format {
    Csv,
    Json,
    Insert(String),
}

#[derive(serde::Serialize)]
#[serde(untagged)]
enum Cell<'a> {
    Null,
    Text(&'a str),
    Number(&'a RawValue),
}

fn result_rows(page: &Page, row: Option<usize>) -> TransferResult<Vec<Vec<Cell<'_>>>> {
    if page.truncated {
        return Err(t("Cannot export truncated results"));
    }
    let mut names = HashSet::new();
    if page.columns.is_empty()
        || page
            .columns
            .iter()
            .any(|name| name.trim().is_empty() || !names.insert(name.to_lowercase()))
    {
        return Err(t("Use distinct, nonempty column names"));
    }
    let invalid = t("Incomplete result data");
    let range = match row {
        Some(index) if index < page.rows.len() => index..index + 1,
        Some(_) => return Err(invalid),
        None => 0..page.rows.len(),
    };
    let mut rows = Vec::new();
    for index in range {
        let values = page.rows.get(index).ok_or(invalid)?;
        if values.len() != page.columns.len() {
            return Err(invalid);
        }
        let mut cells = Vec::with_capacity(values.len());
        for (column, value) in values.iter().enumerate() {
            let Some(text) = value.as_deref() else {
                cells.push(Cell::Null);
                continue;
            };
            let flag = |flags: &[Vec<bool>]| {
                if flags.is_empty() {
                    return Ok(false);
                }
                flags
                    .get(index)
                    .and_then(|row| row.get(column))
                    .copied()
                    .ok_or(invalid)
            };
            if flag(&page.binary_cells)?
                || (page.binary_cells.is_empty()
                    && text.starts_with("BLOB (")
                    && text.contains(" bytes) 0x"))
            {
                return Err(t("Binary previews cannot be exported"));
            }
            if flag(&page.numeric_cells)? {
                // Avoid rounding arbitrary precision DECIMAL values through f64.
                let number = serde_json::from_str::<&RawValue>(text)
                    .ok()
                    .filter(|raw| {
                        raw.get() == text
                            && matches!(text.as_bytes().first(), Some(b'-' | b'0'..=b'9'))
                    })
                    .ok_or(t("Cannot export an unsupported number"))?;
                cells.push(Cell::Number(number));
            } else {
                cells.push(Cell::Text(text));
            }
        }
        rows.push(cells);
    }
    Ok(rows)
}

pub(super) fn csv_text(text: &str) -> String {
    let trimmed = text.trim_start_matches(|ch: char| ch.is_whitespace() || ch == '\u{feff}');
    if trimmed.starts_with(['=', '-', '+', '@', '＝', '－', '＋', '＠'])
        || text.starts_with(['\r', '\n', '\t'])
    {
        format!("'{text}")
    } else if text.starts_with('\\') {
        format!("\\{text}")
    } else {
        text.into()
    }
}

fn csv_cell(cell: &Cell<'_>) -> String {
    match cell {
        Cell::Null => String::from("\\N"),
        Cell::Text(text) => csv_text(text),
        Cell::Number(number) => number.get().to_owned(),
    }
}

fn csv_bytes(names: &[String], rows: &[Vec<Cell<'_>>]) -> TransferResult<Vec<u8>> {
    let mut writer = csv::Writer::from_writer(Vec::new());
    let failed = t("Could not export query results");
    writer
        .write_record(names.iter().map(|name| csv_text(name)))
        .map_err(|_| failed)?;
    for row in rows {
        writer
            .write_record(row.iter().map(csv_cell))
            .map_err(|_| failed)?;
    }
    writer.into_inner().map_err(|_| failed)
}

fn safe_sql(text: &str, engine: Engine) -> bool {
    !text.chars().any(|ch| {
        ch.is_control() || matches!(ch, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
    }) && (engine == Engine::Sqlite || !text.contains('\\'))
}

fn identifier(name: &str, engine: Engine) -> TransferResult<String> {
    let valid_length = match engine {
        Engine::Postgres => name.len() <= 63,
        Engine::Mysql | Engine::Mariadb => name.chars().count() <= 64,
        Engine::Sqlite => name.len() <= 512,
        _ => false,
    };
    if name.is_empty() || !valid_length || !safe_sql(name, engine) {
        return Err(t("Invalid database object name"));
    }
    let delimiter = if matches!(engine, Engine::Mysql | Engine::Mariadb) {
        '`'
    } else {
        '"'
    };
    let escaped = name.replace(delimiter, &format!("{delimiter}{delimiter}"));
    Ok(format!("{delimiter}{escaped}{delimiter}"))
}

fn insert_sql(
    table: &str,
    engine: Engine,
    columns: &[String],
    rows: &[Vec<Cell<'_>>],
) -> TransferResult<String> {
    if rows.is_empty() {
        return Err(t("No data rows"));
    }
    let table = identifier(table, engine)?;
    let names = columns
        .iter()
        .map(|name| identifier(name, engine))
        .collect::<Result<Vec<_>, _>>()?;
    let mut output = format!("INSERT INTO {table} ({}) VALUES ", names.join(", "));
    for (index, row) in rows.iter().enumerate() {
        if index != 0 {
            output.push_str(",\n");
        }
        output.push('(');
        for (index, cell) in row.iter().enumerate() {
            if index != 0 {
                output.push_str(", ");
            }
            match cell {
                Cell::Null => output.push_str("NULL"),
                Cell::Number(number) => output.push_str(number.get()),
                Cell::Text(text) if safe_sql(text, engine) => {
                    output.push('\'');
                    output.push_str(&text.replace('\'', "''"));
                    output.push('\'');
                }
                Cell::Text(_) => return Err(t("Cannot safely quote this value in SQL")),
            }
        }
        output.push(')');
    }
    output.push(';');
    Ok(output)
}

fn file_bytes(page: &Page, engine: Engine, format: &Format) -> TransferResult<Vec<u8>> {
    let rows = result_rows(page, None)?;
    match format {
        Format::Json => {
            let records: Vec<indexmap::IndexMap<_, _>> = rows
                .iter()
                .map(|row| page.columns.iter().zip(row).collect())
                .collect();
            serde_json::to_vec(&records).map_err(|_| t("Could not export query results"))
        }
        Format::Csv => csv_bytes(&page.columns, &rows),
        Format::Insert(table) => {
            insert_sql(table, engine, &page.columns, &rows).map(String::into_bytes)
        }
    }
}

fn source_name(engine: Engine, name: &Ident) -> Option<String> {
    match (engine, name.quote_style) {
        (Engine::Postgres, None) => Some(name.value.to_ascii_lowercase()),
        (Engine::Mysql | Engine::Mariadb, Some('"')) => None,
        _ => Some(name.value.clone()),
    }
}

pub(super) fn insert_target(
    operation: &Operation,
    engine: Engine,
    columns: &[String],
) -> Option<String> {
    let dialect: &dyn Dialect = match engine {
        Engine::Sqlite => &SQLiteDialect {},
        Engine::Postgres => &PostgreSqlDialect {},
        Engine::Mysql | Engine::Mariadb => &MySqlDialect {},
        _ => return None,
    };
    let sql = match operation {
        Operation::Browse { object, .. } => return Some(object.clone()),
        Operation::Query(sql) => sql,
        _ => return None,
    };
    let statements = Parser::new(dialect)
        .with_recursion_limit(32)
        .try_with_sql(sql)
        .ok()?
        .parse_statements()
        .ok()?;
    let [Statement::Query(query)] = statements.as_slice() else {
        return None;
    };
    let SetExpr::Select(select) = query.body.as_ref() else {
        return None;
    };
    let [source] = select.from.as_slice() else {
        return None;
    };
    let TableFactor::Table {
        name,
        args: None,
        alias,
        ..
    } = &source.relation
    else {
        return None;
    };
    let [table] = name.0.as_slice() else {
        return None;
    };
    if query.with.is_some()
        || !query.pipe_operators.is_empty()
        || !source.joins.is_empty()
        || select.into.is_some()
        || select.exclude.is_some()
        || alias
            .as_ref()
            .is_some_and(|alias| !alias.columns.is_empty())
    {
        return None;
    }
    let table = source_name(engine, table.as_ident()?)?;
    let qualifier = match alias {
        Some(alias) => source_name(engine, &alias.name)?,
        None => table.clone(),
    };
    let wildcard = match select.projection.as_slice() {
        [SelectItem::Wildcard(options)] => options == &Default::default(),
        [
            SelectItem::QualifiedWildcard(
                SelectItemQualifiedWildcardKind::ObjectName(prefix),
                options,
            ),
        ] => {
            let [part] = prefix.0.as_slice() else {
                return None;
            };
            options == &Default::default() && source_name(engine, part.as_ident()?)? == qualifier
        }
        _ => false,
    };
    if !wildcard {
        if select.projection.len() != columns.len() {
            return None;
        }
        for (item, column) in select.projection.iter().zip(columns) {
            let name = match item {
                SelectItem::UnnamedExpr(Expr::Identifier(name)) => name,
                SelectItem::UnnamedExpr(Expr::CompoundIdentifier(parts)) => {
                    let [prefix, name] = parts.as_slice() else {
                        return None;
                    };
                    if source_name(engine, prefix)? != qualifier {
                        return None;
                    }
                    name
                }
                _ => return None,
            };
            if source_name(engine, name)? != *column {
                return None;
            }
        }
    }
    Some(table)
}

#[derive(Clone, Copy)]
enum Command {
    Copy(Selection),
    SelectionCsv,
    SelectionJson,
    ColumnName(usize),
    Inspect,
    Edit,
    Insert(Option<usize>),
    AllCsv,
    AllJson,
    AllInsert,
    Csv,
    Json,
}

fn entry(
    console: &WeakEntity<Console>,
    page: &Arc<Page>,
    label: &'static str,
    command: Command,
    selection: Option<Selection>,
) -> ui::ContextMenuEntry {
    let console = console.clone();
    let page = page.clone();
    let icon = match command {
        Command::Copy(_) | Command::ColumnName(_) => IconName::Copy,
        Command::Inspect => IconName::Eye,
        Command::Edit => IconName::Pencil,
        Command::Insert(_) | Command::AllInsert => IconName::Code,
        Command::SelectionCsv
        | Command::SelectionJson
        | Command::Json
        | Command::Csv
        | Command::AllCsv
        | Command::AllJson => IconName::File,
    };
    ui::ContextMenuEntry::new(label)
        .icon(icon)
        .handler(move |window, cx| {
            console
                .update(cx, |view, cx| {
                    if !view.current_page(&page, cx) {
                        view.error = Some(t("Results changed. Run the query again.").into());
                        cx.notify();
                        return;
                    }
                    if let Some(selection) = selection {
                        view.select(selection, false, window, cx);
                    }
                    match command {
                        Command::Copy(selection) => {
                            view.selection = Some(selection);
                            view.copy(cx);
                        }
                        Command::ColumnName(index) => {
                            if let Some(name) = page.columns.get(index) {
                                cx.write_to_clipboard(ClipboardItem::new_string(name.clone()));
                            }
                        }
                        Command::Inspect => view.inspect(window, cx),
                        Command::Edit => view.edit_cell(window, cx),
                        Command::SelectionCsv => view.export_selection(Format::Csv, cx),
                        Command::SelectionJson => view.export_selection(Format::Json, cx),
                        Command::Csv => view.export_page(Format::Csv, cx),
                        Command::Json => view.export_page(Format::Json, cx),
                        Command::AllJson => view.export_all(Format::Json, window, cx),
                        Command::AllCsv => view.export_all(Format::Csv, window, cx),
                        Command::AllInsert => {
                            if let Some(table) =
                                insert_target(&view.operation, view.source.engine, &page.columns)
                            {
                                view.export_all(Format::Insert(table), window, cx);
                            } else {
                                view.choose_target(page.clone(), None, true, window, cx);
                            }
                        }
                        Command::Insert(row) => {
                            if let Some(table) =
                                insert_target(&view.operation, view.source.engine, &page.columns)
                            {
                                view.insert(&page, table, row, cx);
                            } else {
                                view.choose_target(page.clone(), row, false, window, cx);
                            }
                        }
                    }
                })
                .log_err();
        })
}

impl Console {
    pub(super) fn current_page(&self, page: &Arc<Page>, cx: &App) -> bool {
        self.running.is_none()
            && !self.has_drafts()
            && !self.stale_result(cx)
            && self.target_active(cx)
            && self
                .page
                .as_ref()
                .is_some_and(|current| Arc::ptr_eq(current, page))
    }

    pub(super) fn result_menu(
        &self,
        selection: Selection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<ContextMenu> {
        let console = cx.weak_entity();
        ContextMenu::build(window, cx, |mut menu, _, cx| {
            let Some(page) = self.page.as_ref() else {
                return menu;
            };
            let action = |label, command| entry(&console, page, label, command, Some(selection));
            if self.has_drafts() || self.stale_result(cx) {
                let view = console.clone();
                return menu.entry(t("Copy selection"), None, move |_, cx| {
                    view.update(cx, |view, cx| view.copy(cx)).log_err();
                });
            }
            if let Selection::Rect { .. } = selection {
                menu = menu.item(action(t("Copy selection"), Command::Copy(selection)));
            }
            if let Selection::Cell(..) = selection {
                menu = menu.item(action(t("Copy Value"), Command::Copy(selection)));
            }
            if let Selection::Row(row) | Selection::Cell(row, _) = selection {
                menu = menu.item(action(t("Copy row"), Command::Copy(Selection::Row(row))));
                if self.sql_result() {
                    menu = menu.item(action(t("Copy row as INSERT"), Command::Insert(Some(row))));
                }
            }
            if let Selection::Column(column) | Selection::Cell(_, column) = selection {
                menu = menu
                    .item(action(t("Copy column name"), Command::ColumnName(column)))
                    .item(action(
                        t("Copy column values"),
                        Command::Copy(Selection::Column(column)),
                    ));
            }
            if let Selection::Cell(..) = selection {
                menu = menu
                    .separator()
                    .item(action(t("View cell value"), Command::Inspect));
                if self.can_edit() {
                    menu = menu.item(action(t("Edit cell"), Command::Edit));
                }
            }
            menu = self.browse_menu(menu, selection, page, &console);
            if let Selection::Cell(_, column) | Selection::Column(column) = selection {
                menu = self.layout_menu(menu, column, &console);
            }
            let page = page.clone();
            let sql = self.sql_result();
            let full = self.can_export_all();
            menu.separator().submenu_with_icon(
                t("Export results"),
                IconName::Download,
                move |menu, _, _| Self::formats(menu, &console, &page, sql, full),
            )
        })
    }

    fn sql_result(&self) -> bool {
        self.source.engine.is_sql()
            && matches!(
                self.operation,
                Operation::Query(_) | Operation::Browse { .. }
            )
    }

    fn formats(
        menu: ContextMenu,
        console: &WeakEntity<Console>,
        page: &Arc<Page>,
        sql: bool,
        full: bool,
    ) -> ContextMenu {
        let action = |label, command| entry(console, page, label, command, None);
        menu.when(full, |menu| {
            menu.header(
                if page
                    .table_view
                    .as_ref()
                    .is_some_and(|view| !view.filters.is_empty())
                {
                    t("All matching rows · re-run read")
                } else {
                    t("All rows · re-run read")
                },
            )
            .item(action(t("JSON array"), Command::AllJson))
            .item(action(t("CSV"), Command::AllCsv))
            .when(sql, |menu| {
                menu.item(action(t("SQL INSERT"), Command::AllInsert))
            })
            .separator()
        })
        .header(t("Current page · new file only"))
        .item(action(t("JSON array"), Command::Json))
        .item(action(t("CSV"), Command::Csv))
        .when(sql, |menu| {
            menu.item(action(t("SQL INSERT"), Command::Insert(None)))
        })
        .separator()
        .label(t("CSV uses \\N for NULL and escapes leading backslashes."))
        .label(t("CSV prefixes formula-like text with an apostrophe."))
    }

    pub(super) fn export_menu(&self, cx: &Context<Self>) -> impl IntoElement {
        let console = cx.weak_entity();
        let page = self.page.clone();
        let sql = self.sql_result();
        let full = self.can_export_all();
        let selected = self.selection;
        PopoverMenu::new("export-results")
            .trigger_with_tooltip(
                tool("export-page", IconName::Download, t("Export results")).disabled(
                    self.exporting.is_some()
                        || !self.target_active(cx)
                        || self.has_drafts()
                        || self.stale_result(cx),
                ),
                Tooltip::text(t("Export results")),
            )
            .menu(move |window, cx| {
                let page = page.as_ref()?;
                Some(ContextMenu::build(window, cx, |menu, _, _| {
                    let menu = menu.when_some(selected, |menu, selection| {
                        menu.header(t("Selection · new file only"))
                            .item(entry(
                                &console,
                                page,
                                t("CSV"),
                                Command::SelectionCsv,
                                Some(selection),
                            ))
                            .item(entry(
                                &console,
                                page,
                                t("JSON array"),
                                Command::SelectionJson,
                                Some(selection),
                            ))
                            .separator()
                    });
                    Self::formats(menu, &console, page, sql, full)
                }))
            })
            .anchor(gpui::Anchor::TopRight)
    }

    fn insert(&mut self, page: &Page, table: String, row: Option<usize>, cx: &mut Context<Self>) {
        if let Some(row) = row {
            let statement = result_rows(page, Some(row))
                .and_then(|rows| insert_sql(&table, self.source.engine, &page.columns, &rows));
            match statement {
                Ok(text) => cx.write_to_clipboard(ClipboardItem::new_string(text)),
                Err(error) => {
                    self.error = Some(error.into());
                    cx.notify();
                }
            }
        } else {
            self.export_page(Format::Insert(table), cx);
        }
    }

    fn choose_target(
        &self,
        page: Arc<Page>,
        row: Option<usize>,
        full: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let workspace = self.panel.read(cx).workspace.clone();
        let console = cx.weak_entity();
        window.defer(cx, move |window, cx| {
            workspace
                .update(cx, |workspace, cx| {
                    workspace.toggle_modal(window, cx, |window, cx| {
                        let editor = cx.new(|cx| {
                            let mut editor = Editor::single_line(window, cx);
                            editor.set_show_edit_predictions(Some(false), window, cx);
                            editor.set_placeholder_text(t("Target table name"), window, cx);
                            editor
                        });
                        InsertTarget {
                            editor,
                            page,
                            console,
                            row,
                            full,
                            invalid: false,
                        }
                    });
                })
                .log_err();
        });
    }
}

struct InsertTarget {
    editor: Entity<Editor>,
    page: Arc<Page>,
    console: WeakEntity<Console>,
    row: Option<usize>,
    full: bool,
    invalid: bool,
}

impl workspace::ModalView for InsertTarget {}
impl EventEmitter<DismissEvent> for InsertTarget {}
impl Focusable for InsertTarget {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.editor.focus_handle(cx)
    }
}

impl InsertTarget {
    fn confirm(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let name = self.editor.read(cx).text(cx);
        if name.trim().is_empty()
            || name.trim() != name
            || name.contains(['.', '\\'])
            || !self
                .console
                .read_with(cx, |view, _| identifier(&name, view.source.engine).is_ok())
                .unwrap_or(false)
        {
            self.invalid = true;
            cx.notify();
            return;
        }
        self.console
            .update(cx, |view, cx| {
                if view.current_page(&self.page, cx) {
                    if self.full {
                        view.export_all(Format::Insert(name), window, cx);
                    } else {
                        view.insert(&self.page, name, self.row, cx);
                    }
                } else {
                    view.error = Some(t("Results changed. Run the query again.").into());
                    cx.notify();
                }
            })
            .log_err();
        cx.emit(DismissEvent);
    }
}

impl Render for InsertTarget {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let label = if self.row.is_some() {
            t("Copy row as INSERT")
        } else {
            t("Export as INSERT")
        };
        v_flex()
            .key_context("DatabaseInsertTarget")
            .on_action(cx.listener(|this, _: &menu::Confirm, window, cx| this.confirm(window, cx)))
            .on_action(cx.listener(|_, _: &menu::Cancel, _, cx| cx.emit(DismissEvent)))
            .elevation_2(cx)
            .w(rems(28.))
            .max_w(window.viewport_size().width - px(24.))
            .p_3()
            .gap_2()
            .child(Label::new(t("Choose an INSERT target table")).weight(gpui::FontWeight::MEDIUM))
            .child(h_flex().child(crate::connection::input(&self.editor, cx)))
            .child(
                Label::new(t("Result column names will be used as written."))
                    .size(LabelSize::Small)
                    .color(Color::Muted),
            )
            .child(
                div()
                    .id("insert-columns")
                    .max_h(rems(6.))
                    .overflow_y_scroll()
                    .child(Label::new(self.page.columns.join(", ")).size(LabelSize::Small)),
            )
            .when(self.invalid, |view| {
                view.child(Label::new(t("Enter one unqualified table name")).color(Color::Error))
            })
            .child(
                h_flex()
                    .justify_end()
                    .gap_2()
                    .child(
                        Button::new("cancel", t("Cancel"))
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(DismissEvent))),
                    )
                    .child(
                        Button::new("confirm", label)
                            .style(ButtonStyle::Filled)
                            .on_click(cx.listener(|this, _, window, cx| this.confirm(window, cx))),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use database_core::{Grant, Session};
    use uuid::Uuid;

    #[test]
    fn exports_typed_json_objects_and_dialect_specific_insert() {
        let mut page = Page::new(&["amount", "text", "note", "missing"]);
        page.push(vec![
            Some("12345678901234567890.123456789".into()),
            Some("0012".into()),
            Some("".into()),
            None,
        ]);
        page.push(vec![
            Some("-1.25".into()),
            Some("O'Reilly".into()),
            Some("NULL".into()),
            None,
        ]);
        page.numeric_cells = vec![vec![true, false, false, false]; 2];
        page.next = Some(2);
        let json = file_bytes(&page, Engine::Sqlite, &Format::Json).expect("typed JSON");
        assert_eq!(json, br#"[{"amount":12345678901234567890.123456789,"text":"0012","note":"","missing":null},{"amount":-1.25,"text":"O'Reilly","note":"NULL","missing":null}]"#);
        let sql = file_bytes(&page, Engine::Postgres, &Format::Insert("t\"1".into()))
            .expect("page INSERT");
        assert_eq!(sql, b"INSERT INTO \"t\"\"1\" (\"amount\", \"text\", \"note\", \"missing\") VALUES (12345678901234567890.123456789, '0012', '', NULL),\n(-1.25, 'O''Reilly', 'NULL', NULL);");
        let cells = result_rows(&page, Some(1)).expect("second row");
        let row = insert_sql("t`1", Engine::Mariadb, &page.columns, &cells).expect("row INSERT");
        assert_eq!(
            row,
            "INSERT INTO `t``1` (`amount`, `text`, `note`, `missing`) VALUES (-1.25, 'O''Reilly', 'NULL', NULL);"
        );
    }

    #[test]
    fn csv_preserves_quoted_fields_and_guards_formulas_in_headers_and_values() {
        let mut page = Page::new(&["=header", "empty", "literal", "text", "formula", "number"]);
        page.push(vec![
            None,
            Some("".into()),
            Some("\\N".into()),
            Some("a,\"b\"\nnext".into()),
            Some("  =1+1".into()),
            Some("-12".into()),
        ]);
        page.numeric_cells = vec![vec![false, false, false, false, false, true]];
        let bytes = file_bytes(&page, Engine::Sqlite, &Format::Csv).expect("CSV");
        let mut reader = csv::Reader::from_reader(bytes.as_slice());
        assert_eq!(reader.headers().expect("header").get(0), Some("'=header"));
        assert_eq!(
            reader
                .records()
                .next()
                .expect("one row")
                .expect("valid row"),
            vec!["\\N", "", "\\\\N", "a,\"b\"\nnext", "'  =1+1", "-12"]
        );
    }

    #[test]
    fn rejects_ambiguous_incomplete_and_binary_data() {
        for mut page in [
            Page {
                truncated: true,
                ..Page::new(&["x"])
            },
            Page {
                binary_cells: vec![vec![true]],
                ..Page::new(&["x"])
            },
            Page {
                numeric_cells: vec![vec![true]],
                ..Page::new(&["x"])
            },
            Page::new(&["x", "X"]),
            Page::new(&["x", "y"]),
        ] {
            page.push(vec![Some("1); SELECT 1".into())]);
            for format in [Format::Json, Format::Csv, Format::Insert("people".into())] {
                assert!(file_bytes(&page, Engine::Mysql, &format).is_err());
            }
        }
        let mut page = Page::new(&["x"]);
        page.push(vec![Some("BLOB (1 bytes) 0xff".into())]);
        assert!(result_rows(&page, None).is_err());
        page.binary_cells.push(vec![false]);
        assert!(result_rows(&page, None).is_ok());
        for value in ["line\nbreak", "a\\'b", "\u{202e}reordered"] {
            let mut page = Page::new(&["name"]);
            page.push(vec![Some(value.into())]);
            assert!(file_bytes(&page, Engine::Mysql, &Format::Insert("people".into())).is_err());
        }
    }

    #[test]
    fn infers_a_single_table_only_from_the_operation_that_produced_the_page() {
        let columns = vec!["id".to_owned()];
        let target =
            |sql: &str| insert_target(&Operation::Query(sql.into()), Engine::Postgres, &columns);
        assert_eq!(
            target("SELECT * FROM People WHERE id > 2 LIMIT 3").as_deref(),
            Some("people")
        );
        assert_eq!(
            target("SELECT id FROM \"People\"").as_deref(),
            Some("People")
        );
        assert_eq!(
            target("SELECT p.id FROM people AS p").as_deref(),
            Some("people")
        );
        assert_eq!(
            target("SELECT p.* FROM people AS p").as_deref(),
            Some("people")
        );
        let browse = Operation::Browse {
            object: "Mixed Case".into(),
            offset: 250,
        };
        assert_eq!(
            insert_target(&browse, Engine::Sqlite, &columns).as_deref(),
            Some("Mixed Case")
        );
        assert_eq!(insert_target(&browse, Engine::Redis, &columns), None);
        assert_eq!(
            insert_target(
                &Operation::Describe("people".into()),
                Engine::Sqlite,
                &columns
            ),
            None
        );
        for sql in [
            "SELECT id AS title FROM people",
            "SELECT other_id FROM people",
            "SELECT other.id FROM people AS p",
            "SELECT other.* FROM people",
            "SELECT 1 AS id",
            "SELECT count(*) FROM people",
            "SELECT * FROM people JOIN orders ON people.id = orders.person",
            "SELECT * FROM people UNION SELECT * FROM orders",
            "SELECT * FROM people; SELECT * FROM orders",
            "WITH p AS (SELECT * FROM people) SELECT * FROM p",
            "SELECT * FROM public.people",
            "SELECT * FROM (SELECT * FROM people) AS p",
        ] {
            assert_eq!(target(sql), None, "{sql}");
        }
    }

    #[test]
    fn insert_identifiers_never_truncate_at_the_server() {
        assert!(identifier(&"界".repeat(21), Engine::Postgres).is_ok());
        assert!(identifier(&"界".repeat(22), Engine::Postgres).is_err());
        assert!(identifier(&"界".repeat(64), Engine::Mysql).is_ok());
        assert!(identifier(&"界".repeat(65), Engine::Mariadb).is_err());
    }

    #[test]
    fn files_are_created_once_and_links_are_never_followed() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let file = directory.path().join("results.json");
        let save_file = |path: &Path, bytes: &[u8]| {
            let mut temporary = stream::new_file(path)?;
            temporary.write_all(bytes).map_err(|_| "I/O failure")?;
            stream::persist_new(temporary, path)
        };
        save_file(&file, b"original").expect("new output");
        assert!(save_file(&file, b"replacement").is_err());
        let hard_link = directory.path().join("link");
        std::fs::hard_link(&file, &hard_link)?;
        assert!(save_file(&hard_link, b"replacement").is_err());
        #[cfg(unix)]
        {
            let link = directory.path().join("symbolic");
            std::os::unix::fs::symlink(&file, &link)?;
            assert!(save_file(&link, b"replacement").is_err());
            let missing = directory.path().join("missing");
            let dangling = directory.path().join("dangling");
            std::os::unix::fs::symlink(&missing, &dangling)?;
            assert!(save_file(&dangling, b"replacement").is_err());
            assert!(!missing.exists());
        }
        assert_eq!(std::fs::read(&file)?, b"original");
        Ok(())
    }

    #[gpui::test]
    async fn targets_the_clicked_row_and_never_replaces_or_exports_stale_data(
        cx: &mut gpui::TestAppContext,
    ) {
        let directory = tempfile::tempdir().expect("temporary directory");
        let database = directory.path().join("grid.sqlite");
        std::fs::write(&database, b"original").expect("isolated database fixture");
        let source = Source {
            id: Uuid::new_v4(),
            name: "Transfer fixture".into(),
            engine: Engine::Sqlite,
            route: Default::default(),
            host: String::new(),
            port: 0,
            user: String::new(),
            database: database.to_string_lossy().into_owned(),
            tls: false.into(),
            ca_cert: String::new(),
            read_only: false,
            production: false,
        };
        cx.executor().allow_parking();
        cx.update(|cx| {
            let settings = settings::SettingsStore::test(cx);
            cx.set_global(settings);
            cx.set_global(db::AppDatabase::test_new());
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            editor::init(cx);
            gpui_tokio::init(cx);
        });
        let project = project::Project::test(fs::FakeFs::new(cx.executor()), [], cx).await;
        let (multi, cx) = cx
            .add_window_view(|window, cx| workspace::MultiWorkspace::test_new(project, window, cx));
        let workspace = multi.read_with(cx, |multi, _| multi.workspace().clone());
        workspace.update_in(cx, crate::add_to_workspace);
        cx.run_until_parked();
        let panel = workspace
            .read_with(cx, |workspace, cx| workspace.panel::<DatabasePanel>(cx))
            .expect("database panel");
        panel.update_in(cx, |panel, window, cx| {
            panel.sources.push(crate::Saved {
                source: source.clone(),
                credential: false,
                group: String::new(),
            });
            panel.connections.insert(
                source.id,
                crate::Connection {
                    columns: Default::default(),
                    revision: Uuid::new_v4(),
                    session: Session::new(source.clone(), Grant::None),
                    page: Page::default(),
                    filter: String::new(),
                },
            );
            let mut page = Page::new(&["name"]);
            page.push(vec![Some("first".into())]);
            page.push(vec![Some("second".into())]);
            open(
                cx.entity(),
                source,
                Operation::Query("SELECT * FROM people".into()),
                Some(page),
                window,
                cx,
            );
        });
        cx.run_until_parked();
        let console = workspace
            .read_with(cx, |workspace, cx| workspace.active_item_as::<Console>(cx))
            .expect("console");
        let click_menu = |selection, item, cx: &mut gpui::VisualTestContext| {
            let menu = console.update_in(cx, |view, window, cx| {
                view.selection = Some(Selection::Cell(0, 0));
                view.result_menu(selection, window, cx)
            });
            menu.update_in(cx, |menu, window, cx| {
                menu.select_first(&menu::SelectFirst, window, cx);
                for _ in 0..item {
                    menu.select_next(&menu::SelectNext, window, cx);
                }
                menu.confirm(&menu::Confirm, window, cx);
            });
            cx.run_until_parked();
        };
        let clipboard = |cx: &mut gpui::VisualTestContext| {
            cx.read_from_clipboard().and_then(|item| item.text())
        };
        click_menu(Selection::Cell(1, 0), 0, cx);
        assert_eq!(clipboard(cx).as_deref(), Some("second"));
        click_menu(Selection::Column(0), 0, cx);
        assert_eq!(clipboard(cx).as_deref(), Some("name"));
        click_menu(Selection::Row(1), 1, cx);
        assert_eq!(
            clipboard(cx).as_deref(),
            Some("INSERT INTO \"people\" (\"name\") VALUES ('second');")
        );
        console.update(cx, |view, _| {
            view.operation = Operation::Query("SELECT title AS name FROM books".into());
        });
        click_menu(Selection::Row(1), 1, cx);
        let modal = workspace
            .read_with(cx, |workspace, cx| {
                workspace.active_modal::<InsertTarget>(cx)
            })
            .expect("ambiguous projection requires an explicit target");
        modal.update_in(cx, |target, window, cx| {
            target.confirm(window, cx);
            assert!(target.invalid);
            target
                .editor
                .update(cx, |editor, cx| editor.set_text("titles", window, cx));
            target.confirm(window, cx);
        });
        cx.run_until_parked();
        assert_eq!(
            clipboard(cx).as_deref(),
            Some("INSERT INTO \"titles\" (\"name\") VALUES ('second');")
        );
        console.update(cx, |view, cx| view.export_page(Format::Json, cx));
        cx.run_until_parked();
        cx.simulate_new_path_selection(|_| Some(database.clone()));
        cx.run_until_parked();
        assert_eq!(std::fs::read(&database).expect("database"), b"original");
        assert!(console.read_with(cx, |view, _| view.error.is_some()));
        let file = directory.path().join("people.json");
        console.update(cx, |view, cx| view.export_page(Format::Json, cx));
        cx.run_until_parked();
        cx.simulate_new_path_selection(|_| None);
        cx.run_until_parked();
        assert!(console.read_with(cx, |view, _| view.exporting.is_none()));
        console.update(cx, |view, cx| view.export_page(Format::Json, cx));
        cx.run_until_parked();
        cx.simulate_new_path_selection(|_| Some(file.clone()));
        cx.run_until_parked();
        assert_eq!(
            std::fs::read(file).expect("saved JSON"),
            br#"[{"name":"first"},{"name":"second"}]"#
        );
        assert!(console.read_with(cx, |view, _| view.error.is_none()));
        let stale = directory.path().join("stale.json");
        console.update(cx, |view, cx| view.export_page(Format::Json, cx));
        cx.run_until_parked();
        console.update(cx, |view, cx| view.load(Page::new(&["other"]), cx));
        cx.simulate_new_path_selection(|_| Some(stale.clone()));
        cx.run_until_parked();
        assert!(!stale.exists());
    }
}

#[cfg(test)]
impl Console {
    pub(super) fn test_matching_csv(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.export_all(Format::Csv, window, cx);
    }
}
