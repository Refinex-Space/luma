mod browse;
mod completion;
mod drafts;
mod edit;
mod execution;
mod find;
pub(super) mod history;
mod navigation;
mod sql;
mod target;
mod transfer;
mod windows;
#[cfg(test)]
pub(super) use target::test_targets;
#[cfg(test)]
pub(super) use transfer::test_export;
pub(super) use windows::QueryWindows;

use super::DatabasePanel;
use database_core::{Engine, MAX_CELL, MAX_ROWS, Operation, Page, Source};
use editor::{Editor, MinimapVisibility};
use gpui::{
    ClipboardItem, Entity, EventEmitter, FocusHandle, Focusable, KeyDownEvent, ScrollStrategy,
    Task, actions, point,
};
use language::Buffer;
use multi_buffer::MultiBufferOffset;
use std::{ops::Range, sync::Arc, time::Instant};
use ui::{
    ColumnWidthConfig, ResizableColumnsState, SpinnerLabel, Table, TableInteractionState,
    TableResizeBehavior, Tooltip, prelude::*,
};
use util::ResultExt as _;
use workspace::item::Item;

actions!(
    database,
    [
        RunQuery,
        StopQuery,
        RunScript,
        GoToDefinition,
        FindReferences
    ]
);

pub(super) fn open(
    panel: Entity<DatabasePanel>,
    source: Source,
    initial: Operation,
    result: Option<Page>,
    window: &mut Window,
    cx: &mut App,
) {
    open_at(panel, source, initial, result, None, window, cx);
}

#[cfg(test)]
pub(super) fn viewing_shared_result(workspace: &workspace::Workspace, cx: &App) -> bool {
    workspace
        .active_item_as::<Console>(cx)
        .is_some_and(|console| {
            let console = console.read(cx);
            console.snapshot
                && console.binding.is_none()
                && console.sql.is_none()
                && console.running.is_none()
                && console.editor.read(cx).read_only(cx)
                && console.page.as_deref().is_some_and(|page| !page.editable)
        })
}

pub(super) fn open_shared_result(
    panel: Entity<DatabasePanel>,
    source: Source,
    operation: Operation,
    mut result: Page,
    reference: uuid::Uuid,
    window: &mut Window,
    cx: &mut App,
) {
    result.editable = false;
    open_at(
        panel,
        source,
        operation,
        Some(result),
        Some(navigation::DefinitionAt::SharedResult(reference)),
        window,
        cx,
    );
}

pub(super) fn open_column(
    panel: Entity<DatabasePanel>,
    source: Source,
    table: String,
    name: String,
    window: &mut Window,
    cx: &mut App,
) {
    open_at(
        panel,
        source,
        Operation::Describe(table),
        None,
        Some(navigation::DefinitionAt::Column(name)),
        window,
        cx,
    );
}

pub(super) fn open_routine(
    panel: Entity<DatabasePanel>,
    source: Source,
    name: String,
    kind: String,
    window: &mut Window,
    cx: &mut App,
) {
    open_at(
        panel,
        source,
        Operation::Routine(name),
        None,
        Some(navigation::DefinitionAt::RoutineKind(kind)),
        window,
        cx,
    );
}

pub(super) fn open_search_hit(
    panel: Entity<DatabasePanel>,
    origin: database_core::Session,
    source: Source,
    operation: Operation,
    kind: Option<String>,
    window: &mut Window,
    cx: &mut App,
) {
    open_at(
        panel,
        source,
        operation,
        None,
        Some(navigation::DefinitionAt::SearchHit { origin, kind }),
        window,
        cx,
    );
}

fn open_at(
    panel: Entity<DatabasePanel>,
    source: Source,
    initial: Operation,
    result: Option<Page>,
    target: Option<navigation::DefinitionAt>,
    window: &mut Window,
    cx: &mut App,
) {
    window.defer(cx, move |window, cx| {
        let Some(workspace) = panel.read(cx).workspace.upgrade() else {
            return;
        };
        let mut routine_kind = None;
        let mut query_name = None;
        let snapshot = matches!(target, Some(navigation::DefinitionAt::SharedResult(_)));
        let (field, jump) = match target {
            Some(navigation::DefinitionAt::SharedResult(reference)) => {
                if result.is_none()
                    || !panel.read(cx).shares.iter().any(|share| {
                        share.reference() == reference
                            && share.current()
                            && share.session.source() == &source
                    })
                {
                    return;
                }
                (None, None)
            }
            Some(navigation::DefinitionAt::DraftName(name)) => {
                query_name = Some(name);
                (None, None)
            }
            Some(navigation::DefinitionAt::SearchHit { origin, kind }) => {
                if !origin.active()
                    || !panel
                        .read(cx)
                        .tree_session(origin.source())
                        .is_ok_and(|(session, _)| session.id == origin.id)
                {
                    return;
                }
                routine_kind = kind;
                (None, None)
            }
            Some(navigation::DefinitionAt::RoutineKind(kind)) => {
                routine_kind = Some(kind);
                (None, None)
            }
            Some(navigation::DefinitionAt::Column(name)) => (Some(name), None),
            Some(navigation::DefinitionAt::Call {
                origin,
                search,
                range,
            }) => {
                let Some(origin) = origin.upgrade() else {
                    return;
                };
                if origin.read(cx).source != source || !origin.read(cx).current_search(search, cx) {
                    return;
                }
                (None, Some(range))
            }
            None => (None, None),
        };
        // Following an approved result must not create a new SQL session or
        // trigger catalog reads if the underlying database has since changed.
        let binding = if snapshot {
            None
        } else {
            panel.update(cx, |panel, _| panel.bind_query(&source)).ok()
        };
        let text =
            if let (Engine::Redis, Operation::Browse { object, .. }) = (source.engine, &initial) {
                let kind = panel
                    .read(cx)
                    .connections
                    .get(&source.id)
                    .filter(|connection| connection.session.source() == &source)
                    .and_then(|connection| {
                        connection
                            .page
                            .rows
                            .iter()
                            .find(|row| row.first().and_then(Option::as_ref) == Some(object))
                    })
                    .and_then(|row| row.get(1))
                    .and_then(Option::as_deref)
                    .unwrap_or_default();
                crate::tree::redis_read(object, kind)
            } else if let (Engine::Elasticsearch, Operation::Describe(index)) =
                (source.engine, &initial)
            {
                format!("GET /{index}/_mapping")
            } else {
                initial_text(source.engine, &initial)
            };
        let buffer = cx.new(|cx| Buffer::local(text, cx));
        if !snapshot && source.engine.is_sql() {
            let languages = workspace.read(cx).project().read(cx).languages().clone();
            if languages.available_language_for_name("SQL").is_some() {
                let language = languages.language_for_name("SQL");
                let buffer = buffer.downgrade();
                cx.spawn(async move |cx| {
                    if let Some(language) = language.await.log_err()
                        && let Some(buffer) = buffer.upgrade()
                    {
                        buffer.update(cx, |buffer, cx| buffer.set_language(Some(language), cx));
                    }
                })
                .detach();
            }
        }
        let editor = cx.new(|cx| {
            let mut editor = Editor::for_buffer(buffer, None, window, cx);
            editor.set_read_only(snapshot || matches!(initial, Operation::Routine(_)));
            editor.set_show_edit_predictions(Some(false), window, cx);
            editor.set_minimap_visibility(MinimapVisibility::Disabled, window, cx);
            editor.set_show_git_diff_gutter(false, cx);
            editor.set_show_breakpoints(false, cx);
            editor.set_show_runnables(false, cx);
            editor.set_placeholder_text(
                match source.engine {
                    Engine::Redis => "SCAN 0 MATCH * COUNT 100",
                    Engine::Elasticsearch => "GET /_cluster/health",
                    _ => "SELECT 1",
                },
                window,
                cx,
            );
            editor
        });
        let console = cx.new(|cx| {
            let object = match &initial {
                Operation::Browse { object, .. } | Operation::Describe(object) => {
                    Some(object.clone())
                }
                _ => None,
            };
            let sql = (!snapshot && source.engine.is_sql())
                .then(|| sql::SqlEditor::new(&editor, &panel, window, cx));
            let mut console = Console {
                snapshot,
                query_number: None,
                query_name,
                grid_only: object.is_some() && source.engine.is_sql(),
                binding,
                routine_kind,
                editor_ratio: if matches!(
                    initial,
                    Operation::Browse { .. } | Operation::Describe(_)
                ) {
                    0.20
                } else {
                    0.36
                },
                sql,
                execution: Default::default(),
                navigation: Default::default(),
                field,
                panel,
                source,
                editor,
                object,
                operation: initial.clone(),
                page: None,
                interaction: cx.new(|cx| TableInteractionState::new(cx)),
                grid_columns: None,
                previous: Vec::new(),
                browse_location: None,
                column_start: 0,
                selection: None,
                finder: None,
                detail: None,
                edit: None,
                running: None,
                elapsed: None,
                error: None,
                exporting: None,
                export_status: None,
            };
            if !snapshot && !console.is_definition() {
                console.install_completions(cx);
                console.install_selection_menu(cx);
            }
            if !snapshot {
                console.refresh_sql(window, cx);
            }
            if let Some(page) = result {
                console.present(page, window, cx);
            } else {
                if matches!(
                    initial,
                    Operation::Describe(_)
                        | Operation::Browse { .. }
                        | Operation::Routine(_)
                        | Operation::Catalog { .. }
                        | Operation::Routines
                ) {
                    console.execute(initial.clone(), window, cx);
                }
            }
            console
        });
        if let Some(range) = jump {
            console.update(cx, |console, cx| console.reveal(range, window, cx));
        }
        if !snapshot {
            windows::register(&console, &initial, window, cx);
        }
        workspace.update(cx, |workspace, cx| {
            workspace.add_item_to_active_pane(Box::new(console), None, true, window, cx);
        });
    });
}

fn tool(id: &'static str, icon: IconName, label: impl Into<SharedString>) -> IconButton {
    let label = label.into();
    IconButton::new(id, icon)
        .shape(ui::IconButtonShape::Square)
        .icon_size(IconSize::Small)
        .aria_label(label.clone())
        .tooltip(Tooltip::text(label))
}

fn result_object(operation: &Operation) -> Option<&String> {
    match operation {
        Operation::Browse { object, .. } | Operation::Describe(object) => Some(object),
        _ => None,
    }
}

fn numeric_column(page: &Page, column: usize) -> bool {
    let mut has_numbers = false;
    for (index, row) in page.rows.iter().enumerate() {
        if row.get(column).is_none_or(Option::is_none) {
            continue;
        }
        if page
            .numeric_cells
            .get(index)
            .and_then(|flags| flags.get(column))
            != Some(&true)
        {
            return false;
        }
        has_numbers = true;
    }
    has_numbers
}

fn row_count_label(page: &Page) -> String {
    if page.columns.is_empty() {
        format!(
            "{} {}",
            page.affected,
            if page.affected == 1 {
                ui::t("row affected")
            } else {
                ui::t("rows affected")
            }
        )
    } else {
        format!(
            "{} {}",
            page.rows.len(),
            if page.rows.len() == 1 {
                ui::t("row")
            } else {
                ui::t("rows")
            }
        )
    }
}

fn sqlite_target(name: &str, database: &str) -> String {
    let file = std::path::Path::new(database)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(database);
    if file == name {
        file.to_owned()
    } else {
        format!("{name} · {file}")
    }
}

fn request_templates(engine: Engine, object: &str) -> Vec<(&'static str, String)> {
    match engine {
        Engine::Redis => vec![
            ("PING", "PING".into()),
            ("DBSIZE", "DBSIZE".into()),
            ("INFO server", "INFO server".into()),
            ("SCAN", "SCAN 0 MATCH * COUNT 100".into()),
        ],
        Engine::Elasticsearch => {
            let index = if object.is_empty() { "index" } else { object };
            let mut examples = vec![
                ("GET /_cluster/health", "GET /_cluster/health".into()),
                ("GET _mapping", format!("GET /{index}/_mapping")),
                ("GET _alias", format!("GET /{index}/_alias")),
            ];
            for (label, query) in [
                ("match_all", serde_json::json!({"match_all":{}})),
                ("match", serde_json::json!({"match":{"title":"example"}})),
                ("term", serde_json::json!({"term":{"status":"active"}})),
                (
                    "range",
                    serde_json::json!({"range":{"price":{"gte":10,"lt":100}}}),
                ),
                ("exists", serde_json::json!({"exists":{"field":"title"}})),
            ] {
                let body = serde_json::json!({"size":50,"query":query});
                examples.push((label, format!("POST /{index}/_search\n{body:#}")));
            }
            examples
        }
        _ => Vec::new(),
    }
}

fn request_at(engine: Engine, text: &str, offset: usize) -> Option<&str> {
    let before = text.get(..offset)?;
    let after = text.get(offset..)?;
    let start = before.rfind('\n').map_or(0, |position| position + 1);
    let end = offset + after.find('\n').unwrap_or(after.len());
    let line = text.get(start..end)?.trim();
    if line.is_empty() {
        return None;
    }
    if engine == Engine::Redis {
        return Some(line);
    }
    let is_request = |line: &str| {
        let mut words = line.split_whitespace();
        matches!(
            words.next().map(str::to_ascii_uppercase).as_deref(),
            Some("GET" | "POST" | "PUT" | "DELETE")
        ) && words.next().is_some_and(|path| path.starts_with('/'))
    };
    let mut position = 0;
    let mut current = None;
    for line in text.split_inclusive('\n') {
        if is_request(line) {
            if position > offset {
                return text.get(current?..position).map(str::trim);
            }
            current = Some(position);
        }
        position += line.len();
    }
    text.get(current?..).map(str::trim)
}

fn current_statement(engine: Engine, text: &str, offset: usize) -> Result<String, &'static str> {
    let ranges = database_core::sql_statement_ranges(engine, text)
        .map_err(|_| ui::t("Invalid SQL syntax"))?;
    let range = ranges
        .iter()
        .find(|range| range.start <= offset && offset <= range.end)
        .or_else(|| ranges.first().filter(|range| offset < range.start))
        .or_else(|| ranges.last().filter(|range| offset > range.end))
        .ok_or_else(|| ui::t("Select one statement to run"))?;
    text.get(range.clone())
        .map(str::to_owned)
        .ok_or_else(|| ui::t("Invalid SQL syntax"))
}

pub(super) fn initial_text(engine: Engine, operation: &Operation) -> String {
    match operation {
        Operation::Query(text) => text.clone(),
        Operation::Describe(object) | Operation::Browse { object, .. } => match engine {
            Engine::Redis => serde_json::to_string(object)
                .map(|key| format!("TYPE {key}"))
                .unwrap_or_default(),
            Engine::Elasticsearch => {
                format!("POST /{object}/_search\n{{\"query\": {{\"match_all\": {{}}}}}}")
            }
            _ => {
                let quote = if matches!(engine, Engine::Mysql | Engine::Mariadb) {
                    '`'
                } else {
                    '"'
                };
                let quoted = object.replace(quote, &format!("{quote}{quote}"));
                format!("SELECT * FROM {quote}{quoted}{quote} LIMIT {MAX_ROWS}")
            }
        },
        _ => String::new(),
    }
}

const COLUMNS_PER_VIEW: usize = 32;

#[derive(Clone)]
struct SplitHandle(gpui::EntityId);

struct Console {
    snapshot: bool,
    pub(super) query_number: Option<u64>,
    query_name: Option<String>,
    grid_only: bool,
    binding: Option<Arc<uuid::Uuid>>,
    editor_ratio: f32,
    routine_kind: Option<String>,
    execution: execution::Execution,
    navigation: navigation::Navigation,
    field: Option<String>,
    sql: Option<sql::SqlEditor>,
    panel: Entity<DatabasePanel>,
    source: Source,
    editor: Entity<Editor>,
    object: Option<String>,
    operation: Operation,
    page: Option<Arc<Page>>,
    interaction: Entity<TableInteractionState>,
    grid_columns: Option<GridColumns>,
    browse_location: Option<browse::Location>,
    previous: Vec<u64>,
    column_start: usize,
    selection: Option<Selection>,
    finder: Option<find::Find>,
    detail: Option<Entity<Editor>>,
    edit: Option<edit::Draft>,
    running: Option<Task<()>>,
    elapsed: Option<u128>,
    error: Option<SharedString>,
    exporting: Option<transfer::Progress>,
    export_status: Option<SharedString>,
}

struct GridColumns {
    names: Vec<String>,
    widths: Entity<ResizableColumnsState>,
}

#[derive(Clone, Copy, PartialEq)]
enum Selection {
    Cell(usize, usize),
    Row(usize),
    Column(usize),
}

impl Selection {
    fn project(self, page: &Page) -> Option<Page> {
        let mut selected = Page {
            truncated: page.truncated,
            ..Page::default()
        };
        match self {
            Self::Cell(row, column) => {
                selected.columns.push(page.columns.get(column)?.clone());
                selected
                    .rows
                    .push(vec![page.rows.get(row)?.get(column)?.clone()]);
            }
            Self::Row(row) => {
                selected.columns = page.columns.clone();
                selected.rows.push(page.rows.get(row)?.clone());
            }
            Self::Column(column) => {
                selected.columns.push(page.columns.get(column)?.clone());
                for row in &page.rows {
                    selected.rows.push(vec![row.get(column)?.clone()]);
                }
            }
        }
        Some(selected)
    }
}

impl Console {
    fn grid_only(&self) -> bool {
        if self.snapshot {
            return true;
        }
        self.grid_only
            && self.object.is_some()
            && matches!(
                self.operation,
                Operation::Browse { .. } | Operation::Describe(_)
            )
            && !self.execution.manual()
    }

    fn target_active(&self, cx: &App) -> bool {
        self.binding.as_deref().is_some_and(|id| {
            self.panel
                .read(cx)
                .query_session(&self.source)
                .is_ok_and(|(session, _)| session.id == *id)
        })
    }

    fn check_target(&mut self, cx: &mut Context<Self>) -> bool {
        if !self.target_active(cx) {
            self.error = Some(ui::t("Data source changed. Reopen the console").into());
            cx.notify();
            return false;
        }
        if self.source.lists_databases() {
            self.error = Some(ui::t("Select a database first").into());
            cx.notify();
            return false;
        }
        true
    }

    fn is_definition(&self) -> bool {
        matches!(self.operation, Operation::Routine(_))
    }

    fn input(&self, cx: &mut Context<Self>) -> Result<String, &'static str> {
        self.editor.update(cx, |editor, cx| {
            let selections = editor
                .selections
                .all::<MultiBufferOffset>(&editor.display_snapshot(cx));
            let [selection] = selections.as_slice() else {
                return Err(ui::t("Select one statement to run"));
            };
            let buffer = editor.buffer().read(cx).read(cx);
            let range = if selection.is_empty() {
                MultiBufferOffset(0)..buffer.len()
            } else {
                selection.range()
            };
            if range.end.0.saturating_sub(range.start.0) > MAX_CELL {
                return Err(ui::t("Request exceeds the 16 KiB limit"));
            }
            let text: String = buffer.text_for_range(range).collect();
            if text.trim().is_empty() {
                return Err(ui::t("Enter a query"));
            }
            if self.source.engine.is_sql() && selection.is_empty() {
                return current_statement(self.source.engine, &text, selection.head().0);
            }
            if selection.is_empty() && !self.source.engine.is_sql() {
                if text.trim().lines().count() == 1 {
                    return Ok(text);
                }
                return request_at(self.source.engine, &text, selection.head().0)
                    .map(str::to_owned)
                    .ok_or_else(|| ui::t("Select one request to run"));
            }
            Ok(text)
        })
    }

    fn run(&mut self, explain: bool, script: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.running.is_some()
            || self.exporting.is_some()
            || self.edit.is_some()
            || self.is_definition()
        {
            return;
        }
        if !self.check_target(cx) {
            return;
        }
        let input = if script {
            if !self.source.engine.is_sql() {
                return;
            }
            let editor = self.editor.read(cx);
            if editor.buffer().read(cx).len(cx).0 > MAX_CELL {
                Err(ui::t("Request exceeds the 16 KiB limit"))
            } else {
                Ok(editor.text(cx))
            }
        } else {
            self.input(cx)
        };
        let mut text = match input {
            Ok(text) => text,
            Err(error) => {
                self.error = Some(error.into());
                cx.notify();
                return;
            }
        };
        if explain {
            if !database_core::sql_statement_ranges(self.source.engine, &text)
                .is_ok_and(|ranges| ranges.len() == 1)
            {
                self.error = Some(ui::t("Select one statement to explain").into());
                cx.notify();
                return;
            }
            let prefix = if self.source.engine == Engine::Sqlite {
                "EXPLAIN QUERY PLAN "
            } else {
                "EXPLAIN "
            };
            text.insert_str(0, prefix);
        }
        if self.source.engine.is_sql()
            && let Some(location) = self.location()
        {
            self.browse_location = Some(location);
        }
        self.previous.clear();
        if self.source.engine.is_sql() {
            self.run_script(text, window, cx);
            return;
        }
        self.execute(Operation::Query(text), window, cx);
    }

    fn execute(&mut self, operation: Operation, window: &mut Window, cx: &mut Context<Self>) {
        if self.running.is_some() || self.exporting.is_some() {
            return;
        }
        if !self.check_target(cx) {
            return;
        }
        if self.execution.manual() {
            self.error = Some(ui::t("Finish the current transaction first").into());
            cx.notify();
            return;
        }
        self.export_status = None;
        let preserve = matches!(operation, Operation::Describe(_) | Operation::Browse { .. })
            && self.page.is_some();
        if !preserve {
            self.execution.clear_results();
            self.page = None;
            self.selection = None;
            self.detail = None;
            self.operation = operation.clone();
            self.elapsed = None;
        }
        self.error = None;
        let started = Instant::now();
        let task = DatabasePanel::run(
            self.panel.clone(),
            self.source.clone(),
            operation.clone(),
            window,
            cx,
        );
        self.running = Some(cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            this.update_in(cx, |this, window, cx| {
                this.running = None;
                let elapsed = started.elapsed().as_millis();
                if !this.target_active(cx) {
                    this.error = Some(ui::t("Data source changed. Reopen the console").into());
                    cx.notify();
                    return;
                }
                if matches!(operation, Operation::Query(_)) {
                    this.record_history(&operation, result.is_ok(), elapsed, cx);
                }
                match result {
                    Ok(page) => {
                        this.operation = operation;
                        this.elapsed = Some(elapsed);
                        this.selection = None;
                        this.detail = None;
                        this.execution.clear_results();
                        this.present(page, window, cx);
                    }
                    Err(error) => this.error = Some(ui::t(&error.to_string()).to_owned().into()),
                }
                cx.notify();
            })
            .log_err();
        }));
        cx.notify();
    }

    fn stop(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(progress) = &self.exporting {
            progress.cancel();
            cx.notify();
            return;
        }
        if self.stop_sql(window, cx) {
            return;
        }
        if self.running.take().is_some() {
            self.error =
                Some(ui::t("Stopped waiting. The server may still finish this operation.").into());
            self.focus_handle(cx).focus(window, cx);
            cx.notify();
        }
    }

    fn present(&mut self, mut page: Page, window: &mut Window, cx: &mut Context<Self>) {
        if self.is_definition() {
            if let Some(kind) = self.routine_kind.as_deref() {
                page.rows.retain(|row| {
                    row.get(1)
                        .and_then(Option::as_deref)
                        .is_some_and(|row_kind| row_kind.eq_ignore_ascii_case(kind))
                });
            }
            let definitions = page
                .rows
                .iter()
                .filter_map(|row| row.get(2)?.as_deref())
                .collect::<Vec<_>>();
            if page.truncated || definitions.is_empty() || definitions.len() != page.rows.len() {
                self.error = Some(ui::t("Routine definition is unavailable or incomplete").into());
                return;
            }
            let text = if self.routine_kind.is_none() && page.rows.len() > 1 {
                page.rows
                    .iter()
                    .zip(definitions)
                    .map(|(row, body)| {
                        let kind = row.get(1).and_then(Option::as_deref).unwrap_or_default();
                        format!("-- {kind}\n{body}")
                    })
                    .collect::<Vec<_>>()
                    .join("\n\n")
            } else {
                definitions.join("\n\n")
            };
            self.editor
                .update(cx, |editor, cx| editor.set_text(text, window, cx));
            return;
        }
        self.load(page, cx);
        if let Some(name) = self.field.take()
            && let Some(page) = self.page.as_ref()
            && let Some(row) = page.rows.iter().position(|row| {
                row.first().and_then(Option::as_deref) == Some("column")
                    && row.get(1).and_then(Option::as_deref) == Some(&name)
            })
        {
            self.selection = Some(Selection::Cell(row, 1));
            self.interaction
                .read(cx)
                .scroll_handle
                .scroll_to_item(row, ScrollStrategy::Center);
        }
    }

    fn load(&mut self, page: Page, cx: &mut Context<Self>) {
        self.finder = None;
        self.page = Some(Arc::new(page));
        self.column_start = 0;
        self.prepare_columns(cx);
    }

    fn prepare_columns(&mut self, cx: &mut Context<Self>) {
        let Some(page) = &self.page else {
            return;
        };
        let range =
            self.column_start..(self.column_start + COLUMNS_PER_VIEW).min(page.columns.len());
        let Some(names) = page.columns.get(range.clone()) else {
            self.grid_columns = None;
            return;
        };
        self.interaction
            .read(cx)
            .set_scroll_offset(point(px(0.), px(0.)));
        self.interaction
            .read(cx)
            .horizontal_scroll_handle
            .set_offset(point(px(0.), px(0.)));
        if self
            .grid_columns
            .as_ref()
            .is_some_and(|columns| columns.names == names)
        {
            return;
        }
        let widths = cx.new(|_| {
            let mut widths = vec![rems(3.25)];
            let mut behaviors = vec![TableResizeBehavior::None];
            for column in range {
                let longest = page
                    .rows
                    .iter()
                    .take(40)
                    .filter_map(|row| row.get(column)?.as_ref())
                    .chain(page.columns.get(column))
                    .map(|value| {
                        value
                            .chars()
                            .take(64)
                            .map(|ch| if ch.is_ascii() { 1usize } else { 2 })
                            .sum::<usize>()
                    })
                    .max()
                    .unwrap_or_default();
                let padding = if self.source.engine.is_sql()
                    && matches!(self.operation, Operation::Browse { .. })
                {
                    3.5
                } else {
                    2.
                };
                widths.push(rems((longest as f32 * 0.56 + padding).clamp(6., 30.)));
                behaviors.push(TableResizeBehavior::Resizable);
            }
            ResizableColumnsState::new(names.len() + 1, widths, behaviors)
        });
        self.grid_columns = Some(GridColumns {
            names: names.to_vec(),
            widths,
        });
    }

    fn install_selection_menu(&self, cx: &mut Context<Self>) {
        let console = cx.weak_entity();
        self.editor.update(cx, |editor, _| {
            editor.set_custom_context_menu(move |editor, position, window, cx| {
                let display = editor.display_snapshot(cx);
                if editor.selections.count() != 1
                    || !editor
                        .selections
                        .newest_display(&display)
                        .range()
                        .contains(&position)
                {
                    return None;
                }
                let range = editor
                    .selections
                    .newest::<MultiBufferOffset>(&display)
                    .range();
                let buffer = display.buffer_snapshot();
                let revision = buffer.edit_count();
                let view = console.upgrade()?;
                let query = view.read(cx);
                let shareable = query.can_share_selection(cx)
                    && buffer
                        .text_for_range(range.clone())
                        .any(|part| !part.trim().is_empty());
                let binding = query.binding.as_deref().copied();
                let focus = editor.focus_handle(cx);
                let add = shareable.then(|| {
                    let console = console.clone();
                    ui::ContextMenuEntry::new(ui::t("Add selection to Agent"))
                        .icon(IconName::Sparkle)
                        .handler(move |window, cx| {
                            console
                                .update(cx, |this, cx| {
                                    if this.binding.as_deref().copied() == binding {
                                        this.attach_selection(range.clone(), revision, window, cx);
                                    }
                                })
                                .log_err();
                        })
                });
                Some(ui::ContextMenu::build(window, cx, |menu, _, _| {
                    menu.context(focus)
                        .when_some(add, |menu, entry| menu.item(entry).separator())
                        .action(ui::t("Cut"), Box::new(editor::actions::Cut))
                        .action(ui::t("Copy"), Box::new(editor::actions::Copy))
                        .action(ui::t("Paste"), Box::new(editor::actions::Paste))
                }))
            });
        });
    }

    fn can_share_selection(&self, cx: &App) -> bool {
        self.running.is_none() && self.edit.is_none() && self.shareable_operation(cx)
    }

    fn attach_selection(
        &self,
        range: Range<MultiBufferOffset>,
        revision: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if range.is_empty() || !self.can_share_selection(cx) {
            return;
        }
        let display = self
            .editor
            .update(cx, |editor, cx| editor.display_snapshot(cx));
        let editor = self.editor.read(cx);
        let buffer = display.buffer_snapshot();
        if buffer.edit_count() != revision
            || editor.selections.count() != 1
            || editor
                .selections
                .newest::<MultiBufferOffset>(&display)
                .range()
                != range
        {
            return;
        }
        let text = buffer
            .text_for_range(range)
            .flat_map(str::chars)
            .take(crate::integration::MAX_AGENT_QUERY_CHARS + 1)
            .collect::<String>();
        DatabasePanel::attach(
            self.panel.clone(),
            &self.source,
            &Operation::Query(text),
            None,
            window,
            cx,
        );
    }

    fn attach_results(&self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.may_attach(cx) {
            return;
        }
        let Some(page) = self.page.as_deref() else {
            return;
        };
        let projected;
        let context = if let Some(selection) = self.selection {
            let Some(selection) = selection.project(page) else {
                return;
            };
            projected = selection;
            &projected
        } else {
            page
        };
        DatabasePanel::attach(
            self.panel.clone(),
            &self.source,
            &self.operation,
            Some(context),
            window,
            cx,
        );
    }

    fn select(
        &mut self,
        selected: Selection,
        inspect: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.selection = Some(selected);
        self.interaction
            .read(cx)
            .focus_handle
            .clone()
            .focus(window, cx);
        if inspect {
            self.inspect(window, cx);
        }
        cx.notify();
    }

    fn inspect(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (Some(Selection::Cell(row, column)), Some(page)) = (self.selection, &self.page) else {
            return;
        };
        let Some(cell) = page.rows.get(row).and_then(|row| row.get(column)) else {
            return;
        };
        let text = cell.as_deref().unwrap_or("NULL");
        let viewer = cx.new(|cx| {
            let mut editor = Editor::multi_line(window, cx);
            editor.set_show_edit_predictions(Some(false), window, cx);
            editor.set_minimap_visibility(MinimapVisibility::Disabled, window, cx);
            editor.set_show_gutter(false, cx);
            editor.set_soft_wrap();
            editor.set_text(text.to_owned(), window, cx);
            editor.set_read_only(true);
            editor
        });
        viewer.focus_handle(cx).focus(window, cx);
        self.detail = Some(viewer);
        cx.notify();
    }

    fn copy(&self, cx: &mut Context<Self>) {
        if !self.target_active(cx) || self.running.is_some() {
            return;
        }
        let Some(page) = &self.page else {
            return;
        };
        let value = match self.selection {
            Some(Selection::Cell(row, column)) => {
                let Some(cell) = page.rows.get(row).and_then(|row| row.get(column)) else {
                    return;
                };
                cell.as_deref().unwrap_or("NULL").to_owned()
            }
            Some(Selection::Row(row)) => {
                let Some(cells) = page.rows.get(row) else {
                    return;
                };
                cells
                    .iter()
                    .map(|cell| clipboard_field(cell.as_deref()))
                    .collect::<Vec<_>>()
                    .join("\t")
            }
            Some(Selection::Column(column)) => page
                .rows
                .iter()
                .map(|row| clipboard_field(row.get(column).and_then(Option::as_deref)))
                .collect::<Vec<_>>()
                .join("\n"),
            None => return,
        };
        cx.write_to_clipboard(ClipboardItem::new_string(value));
    }

    fn navigate(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let modifiers = event.keystroke.modifiers;
        if event.keystroke.key == "c"
            && modifiers.number_of_modifiers() == 1
            && modifiers.secondary(cx)
        {
            self.copy(cx);
            cx.stop_propagation();
            return;
        }
        if event.keystroke.key == "f"
            && modifiers.number_of_modifiers() == 1
            && modifiers.secondary(cx)
        {
            self.open_find(window, cx);
            cx.stop_propagation();
            return;
        }
        let Some(page) = &self.page else { return };
        if page.rows.is_empty() || page.columns.is_empty() || event.keystroke.modifiers.modified() {
            return;
        }
        let (row, column) = match self.selection {
            Some(Selection::Cell(row, column)) => (row, column),
            Some(Selection::Row(row)) => (row, self.column_start),
            Some(Selection::Column(column)) => (0, column),
            None => (0, self.column_start),
        };
        let (row, column) = match event.keystroke.key.as_str() {
            "left" => (row, column.saturating_sub(1)),
            "right" => (row, (column + 1).min(page.columns.len() - 1)),
            "up" => (row.saturating_sub(1), column),
            "down" => ((row + 1).min(page.rows.len() - 1), column),
            "enter" => {
                self.inspect(window, cx);
                cx.stop_propagation();
                return;
            }
            _ => return,
        };
        self.reveal_cell(row, column, window, cx);
        self.select(Selection::Cell(row, column), false, window, cx);
        cx.stop_propagation();
    }

    fn reveal_cell(
        &mut self,
        row: usize,
        column: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let index = column % COLUMNS_PER_VIEW;
        if column - index != self.column_start {
            self.column_start = column - index;
            self.prepare_columns(cx);
        }
        if let Some(columns) = &self.grid_columns {
            let handle = &self.interaction.read(cx).horizontal_scroll_handle;
            let widths = columns.widths.read(cx);
            let left = widths.pinned_width(index + 1, window.rem_size())
                - widths.pinned_width(1, window.rem_size());
            let right = widths.pinned_width(index + 2, window.rem_size())
                - widths.pinned_width(1, window.rem_size());
            let offset = -handle.offset().x;
            let viewport = handle.bounds().size.width;
            if left < offset {
                handle.set_offset(point(-left, px(0.)));
            } else if right > offset + viewport {
                handle.set_offset(point(viewport - right, px(0.)));
            }
        }
        self.interaction
            .read(cx)
            .scroll_handle
            .scroll_to_item(row, ScrollStrategy::Nearest);
    }

    fn context_cell(
        &self,
        id: (&'static str, usize),
        selection: Selection,
        cell: impl IntoElement + 'static,
        cx: &Context<Self>,
    ) -> AnyElement {
        if self.snapshot {
            return cell.into_any_element();
        }
        let view = cx.weak_entity();
        ui::right_click_menu(id)
            .trigger(move |_, _, _| cell)
            .maybe_menu(move |window, cx| {
                view.update(cx, |this, cx| {
                    this.select(selection, false, window, cx);
                    this.result_menu(selection, window, cx)
                })
                .ok()
            })
            .into_any_element()
    }

    fn grid(&self, page: &Page, cx: &mut Context<Self>) -> AnyElement {
        let Some(columns) = &self.grid_columns else {
            return div().into_any_element();
        };
        let range = self.column_start..self.column_start + columns.names.len();
        let colors = cx.theme().colors();
        let mut headers = vec![
            h_flex()
                .w_full()
                .pr_1()
                .justify_end()
                .child(Label::new("#").size(LabelSize::Small).color(Color::Muted))
                .into_any_element(),
        ];
        for column in range.clone() {
            let name = page.columns.get(column).cloned().unwrap_or_default();
            let numeric = numeric_column(page, column);
            let active = matches!(self.selection, Some(Selection::Column(index) | Selection::Cell(_, index)) if index == column);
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
                        .rounded_sm()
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
                        .tooltip(Tooltip::text(name))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.select(Selection::Column(column), false, window, cx);
                        })),
                    cx,
                ),
            );
        }
        div()
            .size_full()
            .overflow_hidden()
            .on_action(cx.listener(|this, _: &editor::actions::Copy, _, cx| this.copy(cx)))
            .on_key_down(cx.listener(Self::navigate))
            .child(
                Table::new(headers.len())
                    .interactable(&self.interaction)
                    .width_config(ColumnWidthConfig::Resizable(columns.widths.clone()))
                    .header(headers)
                    .disable_base_style()
                    .pin_cols(1)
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
                        page.rows.len(),
                        cx.processor(move |this, rows: Range<usize>, _, cx| {
                            rows.map(|row| this.cells(row, range.clone(), cx)).collect()
                        }),
                    ),
            )
            .into_any_element()
    }

    fn cells(&self, row: usize, columns: Range<usize>, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let row_number = match &self.operation {
            Operation::Browse { offset, .. } if self.source.engine != Engine::Redis => {
                offset.saturating_add(row as u64 + 1)
            }
            Operation::Query(_) => self.query_offset().saturating_add(row as u64 + 1),
            _ => row as u64 + 1,
        };
        let colors = cx.theme().colors();
        let active = matches!(self.selection, Some(Selection::Row(index) | Selection::Cell(index, _)) if index == row);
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
                        Label::new(row_number.to_string())
                            .size(LabelSize::Small)
                            .buffer_font(cx)
                            .color(if active { Color::Accent } else { Color::Muted }),
                    )
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.select(Selection::Row(row), false, window, cx);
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
        for column in columns {
            let value = values
                .and_then(|row| row.get(column))
                .and_then(Option::as_deref);
            let label = match value {
                None => Label::new("NULL")
                    .size(LabelSize::Small)
                    .italic()
                    .color(placeholder),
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
            let selected_cell = self.selection == Some(Selection::Cell(row, column));
            let selected = self.selection == Some(Selection::Row(row))
                || self.selection == Some(Selection::Column(column));
            let index = row * COLUMNS_PER_VIEW + column % COLUMNS_PER_VIEW;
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
                        .child(label.buffer_font(cx).single_line().truncate())
                        .on_click(cx.listener(
                            move |this, event: &gpui::ClickEvent, window, cx| {
                                this.select(
                                    Selection::Cell(row, column),
                                    event.click_count() > 1,
                                    window,
                                    cx,
                                );
                            },
                        )),
                    cx,
                ),
            );
        }
        cells
    }

    fn may_attach(&self, cx: &App) -> bool {
        self.shareable_operation(cx) && self.panel.read(cx).session(&self.source).is_ok()
    }

    fn shareable_operation(&self, cx: &App) -> bool {
        !self.source.production
            && self.target_active(cx)
            && !matches!(
                self.operation,
                Operation::CallRoutine(_)
                    | Operation::RoutineSignature { .. }
                    | Operation::Routine(_)
                    | Operation::RoutineUses(_)
            )
    }

    fn target(&self) -> String {
        let source = &self.source;
        if source.engine == Engine::Sqlite {
            format!("{} · {}", source.name, source.database)
        } else {
            crate::connection_target(source)
        }
    }

    fn request_tools(&self, cx: &Context<Self>) -> impl IntoElement {
        let panel = self.panel.clone();
        let source = self.source.clone();
        let object = self.object.clone();
        let label = if source.engine == Engine::Redis {
            ui::t("Commands")
        } else {
            ui::t("Requests")
        };
        ui::PopoverMenu::new("request-templates")
            .trigger(
                Button::new("request-template-menu", label)
                    .label_size(LabelSize::Small)
                    .end_icon(Icon::new(IconName::ChevronDown).size(IconSize::Small))
                    .disabled(!self.target_active(cx)),
            )
            .menu(move |window, cx| {
                Some(ui::ContextMenu::build(window, cx, |mut menu, _, _| {
                    menu = menu.header(ui::t("Open in a new console"));
                    for (label, text) in request_templates(
                        source.engine,
                        object.as_deref().unwrap_or(&source.database),
                    ) {
                        let panel = panel.clone();
                        let source = source.clone();
                        menu = menu.entry(label, None, move |window, cx| {
                            open(
                                panel.clone(),
                                source.clone(),
                                Operation::Query(text.clone()),
                                None,
                                window,
                                cx,
                            )
                        });
                    }
                    menu
                }))
            })
    }

    fn toolbar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let busy = self.running.is_some();
        let can_run =
            self.target_active(cx) && self.exporting.is_none() && !self.source.lists_databases();
        let source = &self.source;
        let definition = self.is_definition();
        let switchable = matches!(source.engine, Engine::Mysql | Engine::Mariadb) && !definition;
        h_flex()
            .w_full()
            .flex_none()
            .min_w_0()
            .flex_wrap()
            .px_2()
            .py_1()
            .gap_1()
            .overflow_hidden()
            .bg(cx.theme().colors().panel_background)
            .border_b_1()
            .border_color(cx.theme().colors().border)
            .when(switchable, |bar| {
                bar.child(self.database_selector(cx))
                    .child(ui::Divider::vertical())
            })
            .when(!definition, |bar| {
                bar.child(if busy {
                    Button::new("stop-database-query", ui::t("Stop"))
                        .disabled(self.execution.controlling())
                        .style(ButtonStyle::Filled)
                        .start_icon(
                            Icon::new(IconName::Stop)
                                .size(IconSize::Small)
                                .color(Color::Error),
                        )
                        .tooltip(Tooltip::for_action_title(
                            ui::t("Stop waiting for the server"),
                            &StopQuery,
                        ))
                        .on_click(cx.listener(|this, _, window, cx| this.stop(window, cx)))
                } else {
                    Button::new("run-database-query", ui::t("Run"))
                        .disabled(self.edit.is_some() || !can_run)
                        .style(ButtonStyle::Filled)
                        .start_icon(
                            Icon::new(IconName::PlayFilled)
                                .size(IconSize::Small)
                                .color(Color::Success),
                        )
                        .tooltip(Tooltip::for_action_title(
                            ui::t("Run selection or current statement"),
                            &RunQuery,
                        ))
                        .on_click(
                            cx.listener(|this, _, window, cx| this.run(false, false, window, cx)),
                        )
                })
            })
            .when(definition, |bar| {
                bar.child(
                    Label::new(ui::t("Read-only"))
                        .color(Color::Muted)
                        .size(LabelSize::Small),
                )
            })
            .when(source.engine.is_sql() && !definition, |bar| {
                bar.child(
                    tool("run-script", IconName::FastForward, ui::t("Run script"))
                        .disabled(!can_run || busy || self.edit.is_some())
                        .on_click(
                            cx.listener(|this, _, window, cx| this.run(false, true, window, cx)),
                        ),
                )
                .child(
                    tool("explain-query", IconName::ListTree, ui::t("Explain query"))
                        .disabled(!can_run || busy || self.edit.is_some())
                        .on_click(
                            cx.listener(|this, _, window, cx| this.run(true, false, window, cx)),
                        ),
                )
                .child(self.sql_tools(cx))
                .child(self.transaction_tools(cx))
                .child(ui::Divider::vertical())
            })
            .when(source.engine.is_sql(), |bar| {
                bar.child(self.navigation_tools(cx))
            })
            .when(!source.engine.is_sql(), |bar| {
                bar.child(self.request_tools(cx))
            })
            .when(!definition, |bar| bar.child(self.history_button(cx)))
            .when(!definition && source.engine.is_sql(), |bar| {
                bar.child(self.draft_menu(cx))
            })
            .when(
                !definition && (source.production || source.read_only),
                |bar| {
                    bar.child(
                        Label::new(if source.production {
                            ui::t("Production")
                        } else {
                            ui::t("Read-only")
                        })
                        .size(LabelSize::Small)
                        .color(if source.production {
                            Color::Warning
                        } else {
                            Color::Muted
                        })
                        .flex_none(),
                    )
                },
            )
            .when(switchable, |bar| bar.child(div().flex_1()))
            .when(!switchable, |bar| {
                bar.child(
                    h_flex()
                        .id("database-target")
                        .flex_1()
                        .min_w(rems(11.))
                        .mx_1()
                        .gap_2()
                        .overflow_hidden()
                        .child(
                            Label::new(source.engine.label())
                                .single_line()
                                .size(LabelSize::Small)
                                .color(Color::Muted),
                        )
                        .child(if source.engine == Engine::Sqlite {
                            Label::new(sqlite_target(&source.name, &source.database))
                                .single_line()
                                .truncate_middle()
                                .flex_1()
                        } else {
                            let name = match source.engine {
                                Engine::Redis => format!(
                                    "{} · DB {}",
                                    source.name,
                                    if source.database.is_empty() {
                                        "0"
                                    } else {
                                        source.database.as_str()
                                    }
                                ),
                                _ if source.database.is_empty() => source.name.clone(),
                                _ => format!("{} · {}", source.name, source.database),
                            };
                            Label::new(name).single_line().truncate().flex_1()
                        })
                        .tooltip(Tooltip::text(self.target())),
                )
            })
    }

    fn results_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let busy = self.running.is_some() || self.exporting.is_some();
        let page = self.page.as_deref();
        h_flex()
            .w_full()
            .flex_wrap()
            .flex_none()
            .px_2()
            .py_1()
            .gap_1()
            .min_w_0()
            .overflow_hidden()
            .bg(cx.theme().colors().panel_background)
            .border_y_1()
            .border_color(cx.theme().colors().border)
            .when_some(result_object(&self.operation), |bar, object| {
                bar.child(
                    tool("browse-object", IconName::Table, ui::t("Browse data"))
                        .toggle_state(matches!(self.operation, Operation::Browse { .. }))
                        .selected_style(ButtonStyle::Filled)
                        .selected_icon_color(Color::Accent)
                        .disabled(busy)
                        .on_click(
                            cx.listener(|this, _, window, cx| {
                                this.switch_object(false, window, cx)
                            }),
                        ),
                )
                .child(
                    tool("describe-object", IconName::Info, ui::t("Describe object"))
                        .toggle_state(matches!(self.operation, Operation::Describe(_)))
                        .selected_style(ButtonStyle::Filled)
                        .selected_icon_color(Color::Accent)
                        .disabled(busy)
                        .on_click(
                            cx.listener(|this, _, window, cx| this.switch_object(true, window, cx)),
                        ),
                )
                .child(
                    div()
                        .id("database-object")
                        .max_w(rems(10.))
                        .min_w_0()
                        .overflow_hidden()
                        .child(
                            Label::new(object.clone())
                                .size(LabelSize::Small)
                                .single_line()
                                .truncate(),
                        )
                        .tooltip(Tooltip::text(object.clone())),
                )
            })
            .when(
                self.object.is_some()
                    && self.source.engine.is_sql()
                    && result_object(&self.operation).is_some(),
                |bar| {
                    let label = if self.grid_only() {
                        ui::t("Show SQL editor")
                    } else {
                        ui::t("Hide SQL editor")
                    };
                    bar.child(
                        Button::new("toggle-table-sql", "SQL")
                            .label_size(LabelSize::Small)
                            .disabled(busy || self.execution.manual())
                            .tooltip(Tooltip::text(label))
                            .toggle_state(!self.grid_only())
                            .selected_style(ButtonStyle::Filled)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.grid_only = !this.grid_only;
                                this.focus_handle(cx).focus(window, cx);
                                cx.notify();
                            })),
                    )
                },
            )
            .when(self.grid_only() && self.running.is_some(), |bar| {
                bar.child(
                    tool("stop-table-read", IconName::Stop, ui::t("Stop"))
                        .on_click(cx.listener(|this, _, window, cx| this.stop(window, cx))),
                )
            })
            .when(result_object(&self.operation).is_none(), |bar| {
                bar.when_some(
                    self.object.as_ref().filter(|_| self.source.engine.is_sql()),
                    |bar, object| {
                        bar.child(
                            tool(
                                "return-to-table",
                                IconName::Table,
                                format!("{} · {object}", ui::t("Browse data")),
                            )
                            .disabled(busy || self.execution.manual())
                            .on_click(cx.listener(
                                |this, _, window, cx| this.switch_object(false, window, cx),
                            )),
                        )
                    },
                )
                .child(Label::new(ui::t("Results")).size(LabelSize::Small))
            })
            .when(busy, |bar| bar.child(SpinnerLabel::new()))
            .when_some(page, |bar, page| {
                let count = row_count_label(page);
                bar.child(
                    Label::new(count)
                        .single_line()
                        .color(Color::Muted)
                        .size(LabelSize::Small),
                )
                .when_some(self.read_only_reason(page), |bar, reason| {
                    bar.child(
                        div()
                            .id("read-only-grid")
                            .child(
                                Label::new(ui::t("Read-only"))
                                    .color(Color::Muted)
                                    .size(LabelSize::Small),
                            )
                            .tooltip(Tooltip::text(reason)),
                    )
                })
                .when(page.truncated, |bar| {
                    bar.child(
                        Label::new(ui::t("Truncated"))
                            .size(LabelSize::Small)
                            .color(Color::Warning),
                    )
                })
            })
            .when_some(self.elapsed, |bar, elapsed| {
                bar.child(
                    Label::new(format!("· {elapsed} ms"))
                        .single_line()
                        .color(Color::Muted)
                        .size(LabelSize::Small),
                )
            })
            .child(div().flex_1())
            .when_some(self.exporting.as_ref(), |bar, progress| {
                bar.child(progress.status(cx))
            })
            .when_some(self.export_status.clone(), |bar, status| {
                bar.child(
                    Label::new(status)
                        .color(Color::Muted)
                        .size(LabelSize::Small),
                )
            })
            .when(self.exporting.is_none(), |bar| {
                bar.child(self.result_actions(cx))
            })
    }

    fn result_actions(&self, cx: &Context<Self>) -> impl IntoElement {
        let busy = self.running.is_some() || self.exporting.is_some();
        let page = self.page.as_deref();
        h_flex()
            .gap_0p5()
            .flex_none()
            .flex_wrap()
            .when(
                !self.source.engine.is_sql() && self.detail.is_none(),
                |bar| {
                    let Some(object) = result_object(&self.operation).cloned() else {
                        return bar;
                    };
                    let redis = self.source.engine == Engine::Redis;
                    bar.child(
                        tool(
                            "inspect-object",
                            IconName::ListTree,
                            if redis {
                                ui::t("Manage key…")
                            } else {
                                ui::t("Explore documents")
                            },
                        )
                        .disabled(busy || !self.target_active(cx))
                        .on_click(cx.listener(
                            move |this, _, window, cx| {
                                if redis {
                                    crate::redis_key::open(
                                        this.panel.clone(),
                                        this.source.clone(),
                                        object.clone(),
                                        window,
                                        cx,
                                    );
                                } else {
                                    crate::elastic_view::open(
                                        this.panel.clone(),
                                        this.source.clone(),
                                        object.clone(),
                                        window,
                                        cx,
                                    );
                                }
                            },
                        )),
                    )
                },
            )
            .when(self.detail.is_none() && self.has_query_pages(), |bar| {
                let offset = self.query_offset();
                let count = page.map_or(0, |page| page.rows.len() as u64);
                let range = if count == 0 {
                    ui::t("No rows").to_owned()
                } else {
                    format!("{}–{}", offset + 1, offset.saturating_add(count))
                };
                let disabled = busy || self.execution.manual() || !self.target_active(cx);
                bar.child(
                    tool("previous-query-page", IconName::ChevronLeft, ui::t("Previous page"))
                        .disabled(disabled || !self.has_previous_query_page())
                        .on_click(cx.listener(|this, _, window, cx| this.turn_query_page(false, window, cx))),
                )
                .child(
                    div().id("query-range")
                        .child(Label::new(range).size(LabelSize::Small).buffer_font(cx))
                        .tooltip(Tooltip::text(ui::t(
                            "Re-runs the original query. Use a unique ORDER BY for consistent pages.",
                        ))),
                )
                .child(
                    tool("next-query-page", IconName::ChevronRight, ui::t("Next page"))
                        .disabled(disabled || page.is_none_or(|page| page.next.is_none()))
                        .on_click(cx.listener(|this, _, window, cx| this.turn_query_page(true, window, cx))),
                )
                .child(ui::Divider::vertical())
            })
            .when(self.detail.is_some(), |bar| {
                bar.child(
                    tool("close-value", IconName::Close, ui::t("Close value viewer")).on_click(
                        cx.listener(|this, _, window, cx| {
                            this.detail = None;
                            this.interaction
                                .read(cx)
                                .focus_handle
                                .clone()
                                .focus(window, cx);
                            cx.notify();
                        }),
                    ),
                )
            })
            .when(
                self.detail.is_none()
                    && !self.source.engine.is_sql()
                    && matches!(self.operation, Operation::Browse { .. }),
                |bar| {
                    bar.child(
                        tool(
                            "previous-page",
                            IconName::ChevronLeft,
                            ui::t("Previous page"),
                        )
                        .disabled(busy || self.previous.is_empty())
                        .on_click(
                            cx.listener(|this, _, window, cx| this.turn_page(false, window, cx)),
                        ),
                    )
                    .child(
                        tool("next-page", IconName::ChevronRight, ui::t("Next page"))
                            .disabled(busy || page.is_none_or(|page| page.next.is_none()))
                            .on_click(
                                cx.listener(|this, _, window, cx| this.turn_page(true, window, cx)),
                            ),
                    )
                },
            )
            .when(page.is_some_and(|page| !page.columns.is_empty()), |bar| {
                bar.when(
                    matches!(self.operation, Operation::Browse { .. }) || self.detail.is_some(),
                    |bar| bar.child(ui::Divider::vertical()),
                )
                .when(self.detail.is_none(), |bar| {
                    bar.child(
                        tool("find-in-data", IconName::MagnifyingGlass, ui::t("Find in this page"))
                            .disabled(busy || page.is_none_or(|page| page.rows.is_empty()))
                            .on_click(cx.listener(|this, _, window, cx| this.open_find(window, cx))),
                    ).child(
                        tool("inspect-cell", IconName::Eye, ui::t("View cell value"))
                            .disabled(!matches!(self.selection, Some(Selection::Cell(..))))
                            .on_click(cx.listener(|this, _, window, cx| this.inspect(window, cx))),
                    )
                })
                .when(self.can_edit(), |bar| {
                    bar.child(
                        tool("edit-cell", IconName::Pencil, ui::t("Edit cell"))
                            .disabled(!matches!(self.selection, Some(Selection::Cell(..))))
                            .on_click(
                                cx.listener(|this, _, window, cx| this.edit_cell(window, cx)),
                            ),
                    )
                    .child(
                        tool("delete-row", IconName::Trash, ui::t("Delete row…"))
                            .hover_color(Color::Error)
                            .disabled(!matches!(
                                self.selection,
                                Some(Selection::Cell(..) | Selection::Row(_))
                            ))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.submit_edit(true, window, cx)
                            })),
                    )
                })
                .when_some(self.document_drafts(), |bar, (update, delete)| {
                    bar.child(
                        tool("edit-document", IconName::Pencil, ui::t("Edit document…")).on_click(
                            cx.listener(move |this, _, window, cx| {
                                open(
                                    this.panel.clone(),
                                    this.source.clone(),
                                    Operation::Query(update.clone()),
                                    None,
                                    window,
                                    cx,
                                );
                            }),
                        ),
                    )
                    .child(
                        tool(
                            "delete-document",
                            IconName::Trash,
                            ui::t("Delete document…"),
                        )
                        .hover_color(Color::Error)
                        .on_click(cx.listener(
                            move |this, _, window, cx| {
                                open(
                                    this.panel.clone(),
                                    this.source.clone(),
                                    Operation::Query(delete.clone()),
                                    None,
                                    window,
                                    cx,
                                );
                            },
                        )),
                    )
                })
                .child(ui::Divider::vertical())
                .child(
                    tool("copy-selection", IconName::Copy, ui::t("Copy selection"))
                        .disabled(self.selection.is_none())
                        .on_click(cx.listener(|this, _, _, cx| this.copy(cx))),
                )
                .when(
                    self.source.engine.is_sql()
                        && !self.source.production
                        && !self.source.read_only
                        && !self.execution.manual(),
                    |bar| {
                        bar.child(
                            tool("import-results", IconName::FolderOpen, ui::t("Import data"))
                                .disabled(!self.target_active(cx))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    if this.check_target(cx) {
                                        crate::schema::open_with_table(
                                            this.panel.clone(),
                                            this.source.clone(),
                                            crate::schema::Mode::Import,
                                            result_object(&this.operation).cloned().or_else(|| {
                                                transfer::insert_target(
                                                    &this.operation,
                                                    this.source.engine,
                                                    &this.page.as_ref()?.columns,
                                                )
                                            }),
                                            window,
                                            cx,
                                        );
                                    }
                                })),
                        )
                    },
                )
                .child(self.export_menu(cx))
                .when(self.may_attach(cx), |bar| {
                    bar.child(
                        tool(
                            "attach-results",
                            IconName::Sparkle,
                            ui::t("Add results to Agent"),
                        )
                        .on_click(
                            cx.listener(|this, _, window, cx| this.attach_results(window, cx)),
                        ),
                    )
                })
            })
    }

    fn document_drafts(&self) -> Option<(String, String)> {
        if self.source.engine != Engine::Elasticsearch
            || self.source.read_only
            || self.source.production
        {
            return None;
        }
        // Only browse results carry a known index and an unfiltered document.
        let Operation::Browse { object, .. } = &self.operation else {
            return None;
        };
        let (Selection::Cell(row, _) | Selection::Row(row)) = self.selection? else {
            return None;
        };
        document_drafts(object, self.page.as_deref()?, row)
    }

    fn change_columns(&mut self, next: bool, cx: &mut Context<Self>) {
        self.column_start = if next {
            self.column_start + COLUMNS_PER_VIEW
        } else {
            self.column_start.saturating_sub(COLUMNS_PER_VIEW)
        };
        self.selection = None;
        self.prepare_columns(cx);
        cx.notify();
    }
}

impl Focusable for Console {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        if self.grid_only() {
            self.interaction.read(cx).focus_handle.clone()
        } else {
            self.editor.focus_handle(cx)
        }
    }
}

impl EventEmitter<()> for Console {}

impl Item for Console {
    type Event = ();

    fn tab_content_text(&self, _: usize, cx: &App) -> SharedString {
        if let Some(title) = windows::title(self, cx) {
            return title;
        }
        let name = match &self.operation {
            Operation::Routine(name) => name.as_str(),
            _ => self
                .object
                .as_deref()
                .unwrap_or_else(|| ui::t("Query Console")),
        };
        if matches!(self.source.engine, Engine::Mysql | Engine::Mariadb)
            && !self.source.database.is_empty()
        {
            format!("{name} · {} / {}", self.source.database, self.source.name).into()
        } else {
            format!("{name} · {}", self.source.name).into()
        }
    }

    fn tab_tooltip_text(&self, cx: &App) -> Option<SharedString> {
        Some(format!("{}\n{}", self.tab_content_text(0, cx), self.target()).into())
    }

    fn tab_icon(&self, _: &Window, _: &App) -> Option<Icon> {
        Some(Icon::new(if self.object.is_some() {
            IconName::Table
        } else {
            IconName::Terminal
        }))
    }

    fn show_toolbar(&self) -> bool {
        false
    }
}

impl Render for Console {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let show_results = self.page.is_some() || self.error.is_some() || self.running.is_some();
        if self.snapshot {
            return v_flex()
                .size_full()
                .overflow_hidden()
                .bg(cx.theme().colors().editor_background)
                .child(
                    h_flex()
                        .px_2()
                        .py_1()
                        .gap_2()
                        .child(Icon::new(IconName::Lock).size(IconSize::Small))
                        .child(
                            Label::new(ui::t("Saved result · Read-only"))
                                .size(LabelSize::Small)
                                .color(Color::Muted),
                        ),
                )
                .children(self.find_bar(cx))
                .when_some(self.page.as_deref(), |view, page| {
                    view.child(div().flex_1().w_full().min_h_0().child(self.grid(page, cx)))
                })
                .into_any_element();
        }
        v_flex()
            .size_full()
            .overflow_hidden()
            .key_context("DatabaseConsole")
            .bg(cx.theme().colors().editor_background)
            .on_action(cx.listener(|this, _: &RunQuery, window, cx| {
                if this.editor.focus_handle(cx).contains_focused(window, cx) {
                    this.run(false, false, window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &StopQuery, window, cx| this.stop(window, cx)))
            .on_action(cx.listener(|this, _: &RunScript, window, cx| {
                if this.editor.focus_handle(cx).contains_focused(window, cx) {
                    this.run(false, true, window, cx)
                }
            }))
            .on_action(
                cx.listener(|this, _: &GoToDefinition, window, cx| {
                    this.go_to_definition(window, cx)
                }),
            )
            .on_action(
                cx.listener(|this, _: &FindReferences, window, cx| {
                    this.find_references(window, cx)
                }),
            )
            .on_drag_move(
                cx.listener(|this, event: &gpui::DragMoveEvent<SplitHandle>, _, cx| {
                    if event.drag(cx).0 == cx.entity_id() && event.bounds.size.height > px(0.) {
                        this.editor_ratio = ((event.event.position.y - event.bounds.origin.y)
                            / event.bounds.size.height)
                            .clamp(0.12, 0.75);
                        cx.notify();
                    }
                }),
            )
            .when(!self.grid_only(), |view| view.child(self.toolbar(cx)))
            .when(!self.target_active(cx), |view| {
                view.child(
                    div().px_2().py_1().child(
                        Label::new(ui::t("Data source changed. Reopen the console"))
                            .color(Color::Warning)
                            .size(LabelSize::Small),
                    ),
                )
            })
            .when(!self.grid_only(), |view| {
                view.child(
                    div()
                        .w_full()
                        .when(show_results, |editor| editor.h(relative(self.editor_ratio)))
                        .when(!show_results, |editor| editor.flex_1())
                        .min_h(rems(3.))
                        .overflow_hidden()
                        .child(self.editor.clone()),
                )
            })
            .when(show_results && !self.grid_only(), |view| {
                view.child(
                    div()
                        .id("resize-database-results")
                        .h(px(5.))
                        .w_full()
                        .flex_none()
                        .cursor_row_resize()
                        .hover(|bar| bar.bg(cx.theme().colors().border_focused))
                        .on_drag(SplitHandle(cx.entity_id()), |_, _, _, cx| {
                            cx.new(|_| gpui::Empty)
                        })
                        .on_click(cx.listener(|this, event: &gpui::ClickEvent, _, cx| {
                            if event.click_count() > 1 {
                                this.editor_ratio = 0.36;
                                cx.notify();
                            }
                        })),
                )
            })
            .when(!self.grid_only(), |view| {
                view.child(self.navigation_panel(cx))
            })
            .child(self.result_tabs(cx))
            .when(show_results, |view| {
                if let Some(edit) = &self.edit {
                    view.child(self.edit_bar(edit, cx))
                } else if !self.grid_only() && self.running.is_some() && self.page.is_some() {
                    view.child(h_flex().p_2().child(SpinnerLabel::new()))
                } else {
                    view.child(self.results_bar(cx))
                }
            })
            .children(self.browse_controls(cx))
            .children(self.find_bar(cx))
            .when_some(self.error.clone(), |view, error| {
                view.child(
                    h_flex()
                        .p_2()
                        .gap_2()
                        .flex_none()
                        .overflow_hidden()
                        .child(
                            Icon::new(IconName::CircleHelp)
                                .size(IconSize::Small)
                                .color(Color::Error),
                        )
                        .child(Label::new(error).color(Color::Error).line_clamp(3)),
                )
            })
            .when_some(self.page.as_deref(), |view, page| {
                if let Some(edit) = &self.edit {
                    view.child(self.edit_body(edit, cx))
                } else if self.running.is_some() && !self.grid_only() {
                    view
                } else if let Some(detail) = &self.detail {
                    view.child(
                        div()
                            .flex_1()
                            .min_h_0()
                            .overflow_hidden()
                            .child(detail.clone()),
                    )
                } else if page.columns.is_empty() {
                    view.child(
                        h_flex()
                            .flex_1()
                            .justify_center()
                            .gap_2()
                            .child(Icon::new(IconName::Check).color(Color::Success))
                            .child(Label::new(ui::t("Command completed"))),
                    )
                } else {
                    let count = page.columns.len();
                    view.child(
                        div()
                            .flex_1()
                            .min_h_0()
                            .w_full()
                            .overflow_hidden()
                            .child(self.grid(page, cx)),
                    )
                    .when(count > COLUMNS_PER_VIEW, |view| {
                        view.child(
                            h_flex()
                                .justify_end()
                                .gap_1()
                                .flex_none()
                                .px_2()
                                .child(
                                    tool(
                                        "previous-columns",
                                        IconName::ChevronLeft,
                                        ui::t("Previous columns"),
                                    )
                                    .disabled(self.column_start == 0)
                                    .on_click(
                                        cx.listener(|this, _, _, cx| {
                                            this.change_columns(false, cx)
                                        }),
                                    ),
                                )
                                .child(
                                    Label::new(format!(
                                        "{}–{} / {count}",
                                        self.column_start + 1,
                                        (self.column_start + COLUMNS_PER_VIEW).min(count)
                                    ))
                                    .size(LabelSize::Small),
                                )
                                .child(
                                    tool(
                                        "next-columns",
                                        IconName::ChevronRight,
                                        ui::t("Next columns"),
                                    )
                                    .disabled(self.column_start + COLUMNS_PER_VIEW >= count)
                                    .on_click(
                                        cx.listener(|this, _, _, cx| this.change_columns(true, cx)),
                                    ),
                                ),
                        )
                    })
                }
            })
            .into_any_element()
    }
}

fn document_drafts(index: &str, page: &Page, row: usize) -> Option<(String, String)> {
    if page.truncated {
        return None;
    }
    let [Some(id), Some(sequence), Some(term), Some(document)] = page.rows.get(row)?.as_slice()
    else {
        return None;
    };
    if id.is_empty()
        || id == "."
        || id == ".."
        || id.len() > 512
        || !id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
    {
        return None;
    }
    let sequence = sequence.parse::<u64>().ok()?;
    let term = term.parse::<std::num::NonZeroU64>().ok()?;
    let path = format!("/{index}/_doc/{id}?if_seq_no={sequence}&if_primary_term={term}");
    let update = format!("PUT {path}\n{document}");
    (update.len() <= MAX_CELL).then(|| (update, format!("DELETE {path}")))
}

fn clipboard_field(value: Option<&str>) -> String {
    let Some(value) = value else {
        return "NULL".into();
    };
    let mut value = value.replace(['\r', '\n', '\t'], " ");
    if value.trim_start().starts_with(['=', '+', '-', '@']) && value.parse::<f64>().is_err() {
        value.insert(0, '\'');
    }
    value
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn current_statement_does_not_execute_an_adjacent_mutation() {
        let text = "SELECT 'a;b'; DELETE FROM books WHERE id = 1;";
        assert_eq!(
            current_statement(Engine::Sqlite, text, 4),
            Ok("SELECT 'a;b'".into())
        );
        assert!(current_statement(Engine::Sqlite, text, 13).is_err());
        assert_eq!(
            current_statement(Engine::Sqlite, text, text.len()),
            Ok("DELETE FROM books WHERE id = 1".into())
        );
    }

    #[test]
    fn identifies_an_ad_hoc_result_independently_of_the_original_object() {
        let object = String::from("users");
        let operation = Operation::Query("SELECT * FROM orders".into());
        assert_eq!(result_object(&operation), None);
        let browse = Operation::Browse {
            object: object.clone(),
            offset: 0,
        };
        assert_eq!(result_object(&browse), Some(&object));
    }

    #[test]
    fn renders_singular_and_plural_row_counts() {
        let mut page = Page::new(&["total"]);
        page.push(vec![Some("4".into())]);
        assert_eq!(row_count_label(&page), format!("1 {}", ui::t("row")));
        page.push(vec![None]);
        assert_eq!(row_count_label(&page), format!("2 {}", ui::t("rows")));
        let page = Page {
            affected: 1,
            ..Page::default()
        };
        assert_eq!(
            row_count_label(&page),
            format!("1 {}", ui::t("row affected"))
        );
    }

    #[test]
    fn keeps_the_sqlite_file_name_visible() {
        assert_eq!(
            sqlite_target("Local", "/a/long/path/dev.sqlite"),
            "Local · dev.sqlite"
        );
    }

    #[test]
    fn request_boundaries_and_templates_are_engine_specific() {
        let commands = "GET a\nHSCAN b 0 COUNT 12\nDEL c";
        assert_eq!(
            request_at(Engine::Redis, commands, 8),
            Some("HSCAN b 0 COUNT 12")
        );
        let requests =
            "GET /books/_mapping\n\nPOST /books/_search\n{\n  \"size\": 1\n}\nDELETE /books/_doc/1";
        assert_eq!(
            request_at(Engine::Elasticsearch, requests, 13),
            Some("GET /books/_mapping")
        );
        assert_eq!(request_at(Engine::Elasticsearch, requests, 20), None);
        assert_eq!(
            request_at(Engine::Elasticsearch, requests, 50),
            Some("POST /books/_search\n{\n  \"size\": 1\n}")
        );
        assert_eq!(
            request_at(Engine::Elasticsearch, requests, requests.len()),
            Some("DELETE /books/_doc/1")
        );
        for engine in [Engine::Redis, Engine::Elasticsearch] {
            let source = Source {
                id: uuid::Uuid::new_v4(),
                engine,
                name: "Demo".into(),
                route: Default::default(),
                host: "127.0.0.1".into(),
                port: engine.port(),
                database: String::new(),
                user: String::new(),
                tls: false.into(),
                ca_cert: String::new(),
                production: false,
                read_only: true,
            };
            for (_, text) in request_templates(engine, "books") {
                assert!(
                    source
                        .risk(&Operation::Query(text))
                        .is_ok_and(|risk| !risk.changes())
                );
            }
            if engine == Engine::Redis {
                for kind in ["hash", "string", "list", "set", "zset", "stream"] {
                    let command = crate::tree::redis_read("item \"key\"", kind);
                    assert!(
                        source
                            .risk(&Operation::Query(command))
                            .is_ok_and(|risk| !risk.changes())
                    );
                }
            }
        }
    }

    #[test]
    fn creates_a_quoted_read_template_without_altering_user_input() {
        let request = Operation::Describe("t`\";test".to_owned());
        assert_eq!(
            initial_text(Engine::Mysql, &request),
            "SELECT * FROM `t``\";test` LIMIT 200"
        );
        assert_eq!(
            initial_text(Engine::Sqlite, &request),
            "SELECT * FROM \"t`\"\";test\" LIMIT 200"
        );
        let text = "SELECT 'one;two'".to_string();
        assert_eq!(
            initial_text(Engine::Postgres, &Operation::Query(text.clone())),
            text
        );
    }

    #[test]
    fn requires_a_version_and_preserves_raw_json_in_document_drafts() {
        let amount = r#"{"price":123456789012345678.0987654321}"#;
        let mut page = Page::new(&["_id", "_seq_no", "_primary_term", "_source"]);
        page.push(vec![
            Some("one".into()),
            Some("2".into()),
            Some("1".into()),
            Some(amount.into()),
        ]);
        let target = "/books/_doc/one?if_seq_no=2&if_primary_term=1";
        assert_eq!(
            document_drafts("books", &page, 0),
            Some((
                format!("PUT {target}\n{amount}"),
                format!("DELETE {target}")
            ))
        );
        page.push(vec![
            Some("two".into()),
            None,
            Some("1".into()),
            Some(amount.into()),
        ]);
        assert!(document_drafts("books", &page, 1).is_none());
        page.truncated = true;
        assert!(document_drafts("books", &page, 0).is_none());
    }

    #[test]
    fn sharing_keeps_only_the_selection_and_preserves_sensitive_column_labels() -> anyhow::Result<()>
    {
        let mut page = Page::new(&["id", "password"]);
        page.push(vec![Some("1".into()), Some("example".into())]);
        page.push(vec![Some("2".into()), None]);
        let view = Selection::Cell(0, 1)
            .project(&page)
            .ok_or_else(|| anyhow::anyhow!("selected cell missing"))?;
        assert_eq!(view.columns, ["password"]);
        assert_eq!(view.rows.len(), 1);
        assert!(!view.agent_summary(true).to_string().contains("example"));
        assert_eq!(
            Selection::Column(0)
                .project(&page)
                .ok_or_else(|| anyhow::anyhow!("selected column missing"))?
                .rows,
            vec![vec![Some(String::from("1"))], vec![Some(String::from("2"))]]
        );
        assert_eq!(
            Selection::Row(1)
                .project(&page)
                .ok_or_else(|| anyhow::anyhow!("selected row missing"))?
                .rows,
            vec![vec![Some(String::from("2")), None]]
        );
        assert!(Selection::Cell(2, 0).project(&page).is_none());
        Ok(())
    }

    #[test]
    fn protects_tabular_clipboard_boundaries() {
        assert_eq!(clipboard_field(None), "NULL");
        assert_eq!(clipboard_field(Some("")), "");
        assert_eq!(clipboard_field(Some("=SUM(1)\t\n")), "'=SUM(1)  ");
        assert_eq!(clipboard_field(Some("-7.0100")), "-7.0100");
    }
}

#[cfg(all(test, target_os = "macos"))]
pub(super) fn visual_result(
    workspace: &Entity<workspace::Workspace>,
    expected: &str,
    cx: &App,
) -> bool {
    workspace
        .read(cx)
        .active_item_as::<Console>(cx)
        .is_some_and(|view| {
            view.read(cx).page.as_ref().is_some_and(|page| {
                page.rows
                    .iter()
                    .flatten()
                    .flatten()
                    .any(|cell| cell == expected)
            })
        })
}
