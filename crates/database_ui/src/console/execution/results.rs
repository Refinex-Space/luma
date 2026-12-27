use super::*;
use database_core::{MAX_BYTES, Risk};
use ui::{ContextMenu, PopoverMenu, t};
use uuid::Uuid;

const RESULT_LIMIT: usize = 16;
// Page::push includes the row slot costs. headers() and the input parser each
// bound an additional MAX_CELL of text; reserve those before dispatching a write.
const PAGE_BUDGET: usize = MAX_BYTES + 2 * MAX_CELL;
const CACHE_BUDGET: usize = RESULT_LIMIT * PAGE_BUDGET;

#[derive(Clone)]
pub(super) struct Origin {
    pub(super) source: Source,
    pub(super) session: Uuid,
    pub(super) generation: u64,
    pub(super) manual: bool,
}

impl Origin {
    pub(super) fn matches(&self, view: &Console) -> bool {
        self.source == view.source
            && view.binding.as_deref() == Some(&self.session)
            && self.generation == view.execution.generation
            && self.manual == view.execution.manual()
            && !view.execution.console.interrupted()
    }

    fn label(&self) -> String {
        let source = &self.source;
        let target = if source.engine == Engine::Sqlite {
            sqlite_target(&source.name, &source.database)
        } else {
            format!("{} / {}", source.name, source.database)
        };
        format!("{target} · {}", session_label(self.session))
    }
}

pub(super) fn session_label(id: Uuid) -> String {
    format!("#{:08x}", id.as_fields().0)
}

#[derive(Clone)]
pub(super) struct Statement {
    pub(super) origin: Arc<Origin>,
    pub(super) sql: Arc<str>,
    range: Option<Range<usize>>,
    error_range: Option<Range<usize>>,
    pub(super) line: usize,
    pub(super) column: usize,
    pub(super) number: usize,
    pub(super) risk: Option<Risk>,
}

impl Statement {
    pub(super) fn parse(
        origin: Arc<Origin>,
        text: String,
        base: Option<(usize, usize, usize)>,
    ) -> anyhow::Result<Vec<Self>> {
        let ranges = sql::statements(origin.source.engine, &text)?;
        ranges
            .into_iter()
            .enumerate()
            .map(|(index, range)| {
                let sql = text
                    .get(range.clone())
                    .ok_or_else(|| anyhow::anyhow!("Invalid SQL tokens"))?;
                let risk = origin.source.risk(&Operation::Query(sql.to_owned())).ok();
                let error_range = if risk.is_none() {
                    database_core::analyze_sql(origin.source.engine, sql)
                        .diagnostic
                        .and_then(|diagnostic| {
                            sql.get(diagnostic.range.clone())?;
                            Some(diagnostic.range)
                        })
                } else {
                    None
                };
                let location = range.start + error_range.as_ref().map_or(0, |error| error.start);
                let prefix = text
                    .get(..location)
                    .ok_or_else(|| anyhow::anyhow!("Invalid SQL tokens"))?;
                let (_, line, column) = base.unwrap_or((0, 1, 1));
                let lines = prefix.matches('\n').count();
                let start = if lines == 0 { column } else { 1 };
                let column = start
                    + prefix
                        .rsplit('\n')
                        .next()
                        .map_or(0, |text| text.chars().count());
                Ok(Self {
                    number: index + 1,
                    sql: sql.into(),
                    origin: origin.clone(),
                    range: base.map(|(offset, _, _)| offset + range.start..offset + range.end),
                    error_range,
                    line: line + lines,
                    column,
                    risk,
                })
            })
            .collect()
    }

    pub(super) fn operation(&self) -> Operation {
        Operation::Query(self.sql.to_string())
    }

    fn summary(&self, page: &Page) -> String {
        if self.risk == Some(Risk::Schema) {
            t("Executed successfully · no result set").to_owned()
        } else if page.truncated {
            format!("{} · {}", row_count_label(page), t("Truncated"))
        } else if page.next.is_some() {
            format!("{} · {}", row_count_label(page), t("Partial result"))
        } else {
            row_count_label(page)
        }
    }

    fn location(&self) -> String {
        format!(
            "{} {} · {}:{}",
            t("Statement"),
            self.number,
            self.line,
            self.column
        )
    }
}

#[derive(Clone, Copy)]
pub(super) enum Outcome {
    Committed,
    RolledBack,
    Unknown,
}

pub(super) struct Message {
    statement: Statement,
    succeeded: bool,
    outcome: Option<Outcome>,
    description: String,
}

struct Grid {
    interaction: Entity<TableInteractionState>,
    columns: Option<GridColumns>,
    selection: Option<Selection>,
}

pub(super) struct ResultSet {
    id: usize,
    batch: u64,
    pub(super) statement: Statement,
    pub(super) page: Arc<Page>,
    pub(super) elapsed: u128,
    pub(super) offset: u64,
    pub(super) previous: Vec<u64>,
    outcome: Option<Outcome>,
    grid: Option<Grid>,
    pinned: bool,
    name: Option<String>,
}

impl ResultSet {
    fn label(&self) -> String {
        self.name
            .clone()
            .unwrap_or_else(|| format!("{} {}", t("Results"), self.id))
    }

    fn bytes(&self) -> usize {
        self.statement.sql.len()
            + self.page.columns.iter().map(String::len).sum::<usize>()
            + self
                .page
                .rows
                .iter()
                .flatten()
                .map(|value| size_of::<Option<String>>() + value.as_ref().map_or(0, String::len))
                .sum::<usize>()
    }
}

impl Execution {
    pub(super) fn active(&self) -> Option<&ResultSet> {
        self.results.get(self.current?)
    }

    pub(super) fn reserve(&mut self, count: usize) -> anyhow::Result<()> {
        let pinned = self.results.iter().filter(|result| result.pinned);
        anyhow::ensure!(
            count + pinned.clone().count() <= RESULT_LIMIT
                && count * PAGE_BUDGET + pinned.map(ResultSet::bytes).sum::<usize>()
                    <= CACHE_BUDGET,
            "Close or unpin results before running this script"
        );
        self.batch += 1;
        self.messages.clear();
        self.control_message = None;
        Ok(())
    }

    pub(super) fn record(
        &mut self,
        statement: Statement,
        elapsed: u128,
        output: &anyhow::Result<Page>,
    ) {
        let status = match output {
            Ok(page) => statement.summary(page),
            Err(error) => format!("{} · {}", t("Script stopped"), t(&error.to_string())),
        };
        let description = format!("{} · {elapsed} ms · {status}", statement.location());
        self.messages.push(Message {
            statement,
            succeeded: output.is_ok(),
            outcome: None,
            description,
        });
    }

    pub(super) fn finish_transaction(&mut self, commit: bool, success: bool) {
        let outcome = if !success {
            Outcome::Unknown
        } else if commit {
            Outcome::Committed
        } else {
            Outcome::RolledBack
        };
        for result in &mut self.results {
            if result.statement.origin.generation == self.generation {
                result.outcome = Some(outcome);
            }
        }
        for message in &mut self.messages {
            if message.statement.origin.generation == self.generation {
                message.outcome = Some(outcome);
            }
        }
    }

    fn with_outcome(
        &self,
        mut text: String,
        statement: &Statement,
        outcome: Option<Outcome>,
    ) -> String {
        if statement.risk.is_some_and(Risk::changes) {
            text.push_str(" · ");
            text.push_str(match outcome {
                Some(Outcome::Committed) => t("Committed"),
                Some(Outcome::RolledBack) => t("Rolled back"),
                Some(Outcome::Unknown) => t("Interrupted · verify state"),
                None if !statement.origin.manual => t("Committed"),
                None if self.console.rolled_back_on_expiry() => t("Rolled back"),
                None if self.console.interrupted() => t("Interrupted · verify state"),
                None => t("Pending commit"),
            });
        }
        text
    }

    pub(in crate::console) fn change_binding(&mut self) {
        self.console.cancel();
        self.console = SqlConsole::default();
        self.generation += 1;
        self.current = None;
        self.messages.clear();
        self.control_message = None;
        self.ticker = None;
    }

    pub(in crate::console) fn clear_results(&mut self) {
        self.current = None;
        self.results.retain(|result| result.pinned);
        self.messages.clear();
        self.control_message = None;
    }
}

impl Console {
    pub(in crate::console) fn query_summary(&self, page: &Page) -> String {
        let Some(result) = self
            .execution
            .active()
            .filter(|result| std::ptr::eq(result.page.as_ref(), page))
        else {
            return row_count_label(page);
        };
        let label = if result.statement.risk == Some(Risk::Schema) {
            t("Executed successfully · no result set").to_owned()
        } else {
            row_count_label(page)
        };
        self.execution
            .with_outcome(label, &result.statement, result.outcome)
    }

    pub(in crate::console) fn stale_result(&self, cx: &App) -> bool {
        self.execution.active().is_some_and(|result| {
            !result.statement.origin.matches(self)
                || !self.target_active(cx)
                || !self
                    .page
                    .as_ref()
                    .is_some_and(|page| Arc::ptr_eq(page, &result.page))
        })
    }

    pub(in crate::console) fn park_result(&mut self) {
        if let Some(index) = self.execution.current.take()
            && let Some(result) = self.execution.results.get_mut(index)
            && self
                .page
                .as_ref()
                .is_some_and(|page| Arc::ptr_eq(page, &result.page))
        {
            result.grid = Some(Grid {
                interaction: self.interaction.clone(),
                columns: self.grid_columns.take(),
                selection: self.selection.take(),
            });
        }
    }

    pub(super) fn accept_result(
        &mut self,
        statement: Statement,
        page: Page,
        elapsed: u128,
        cx: &mut Context<Self>,
    ) {
        self.park_result();
        let execution = &mut self.execution;
        // Keep the previous SELECT available for comparison, and replace older
        // unpinned output only once a new result actually exists.
        if statement.number == 1 {
            let previous = execution.results.last().map(|result| result.batch);
            execution.results.retain(|result| {
                result.pinned
                    || result.statement.origin.source != statement.origin.source
                    || (!page.columns.is_empty()
                        && !result.page.columns.is_empty()
                        && Some(result.batch) == previous)
            });
        }
        if execution.results.len() == RESULT_LIMIT
            && let Some(index) = execution
                .results
                .iter()
                .position(|result| !result.pinned && result.batch != execution.batch)
        {
            execution.results.remove(index);
        }
        execution.last_id += 1;
        let index = execution.results.len();
        execution.results.push(ResultSet {
            id: execution.last_id,
            batch: execution.batch,
            statement,
            page: Arc::new(page),
            elapsed,
            offset: 0,
            previous: Vec::new(),
            outcome: None,
            grid: None,
            pinned: false,
            name: None,
        });
        self.select_result(index, cx);
    }

    pub(in crate::console) fn select_result(&mut self, index: usize, cx: &mut Context<Self>) {
        if self.has_drafts() || self.exporting.is_some() || index >= self.execution.results.len() {
            return;
        }
        self.park_result();
        let Some(result) = self.execution.results.get_mut(index) else {
            return;
        };
        self.execution.current = Some(index);
        self.execution.tab_scroll.scroll_to_item(index);
        self.export_status = None;
        self.operation = result.statement.operation();
        self.finder = None;
        self.page = Some(result.page.clone());
        self.elapsed = Some(result.elapsed);
        self.detail = None;
        if let Some(grid) = result.grid.take() {
            self.interaction = grid.interaction;
            self.grid_columns = grid.columns;
            self.selection = grid.selection;
        } else {
            self.interaction = cx.new(|cx| TableInteractionState::new(cx));
            self.grid_columns = None;
            self.selection = None;
            self.prepare_columns(cx);
        }
        cx.notify();
    }

    pub(in crate::console) fn rename_result(
        &mut self,
        id: usize,
        name: Option<String>,
        cx: &mut Context<Self>,
    ) {
        if let Some(result) = self
            .execution
            .results
            .iter_mut()
            .find(|result| result.id == id)
        {
            result.name = name;
            cx.notify();
        }
    }

    fn close_result(&mut self, id: usize, cx: &mut Context<Self>) {
        if self.running.is_some() || self.exporting.is_some() || self.has_drafts() {
            return;
        }
        let Some(index) = self.execution.current.filter(|_| {
            self.execution
                .active()
                .is_some_and(|result| result.id == id)
        }) else {
            return;
        };
        self.execution.current = None;
        self.execution.results.remove(index);
        if self.execution.results.is_empty() {
            self.page = None;
            self.grid_columns = None;
            self.selection = None;
            self.detail = None;
            self.finder = None;
            self.elapsed = None;
            self.export_status = None;
            self.operation = Operation::Query(String::new());
        } else {
            self.select_result(index.min(self.execution.results.len() - 1), cx);
        }
        cx.notify();
    }

    fn show_statement(
        &mut self,
        statement: &Statement,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !statement.origin.matches(self) || !self.target_active(cx) {
            return;
        }
        let editor = self.editor.read(cx);
        if let Some(range) = &statement.range
            && editor.buffer().read(cx).len(cx).0 <= MAX_CELL
            && editor.text(cx).get(range.clone()) == Some(statement.sql.as_ref())
        {
            self.grid_only = false;
            self.output_mode = OutputMode::Split;
            let location = statement.error_range.as_ref().map_or_else(
                || range.clone(),
                |error| range.start + error.start..range.start + error.end,
            );
            self.reveal(location, window, cx);
            cx.notify();
        } else {
            // Restoring a different query must leave the current SQL draft intact.
            open(
                self.panel.clone(),
                self.source.clone(),
                statement.operation(),
                None,
                window,
                cx,
            );
        }
    }

    fn message_menu(&self, cx: &Context<Self>) -> impl IntoElement {
        let weak = cx.weak_entity();
        PopoverMenu::new("sql-messages")
            .trigger_with_tooltip(
                Button::new("sql-message-list", t("Messages"))
                    .label_size(LabelSize::Small)
                    .end_icon(Icon::new(IconName::ChevronDown).size(IconSize::Small)),
                Tooltip::text(t("Execution messages · stop on first error")),
            )
            .menu(move |window, cx| {
                let view = weak.upgrade()?;
                let view = view.read(cx);
                let execution = &view.execution;
                let active = view.target_active(cx)
                    && execution
                        .messages
                        .first()
                        .is_some_and(|message| message.statement.origin.matches(view));
                let messages = execution
                    .messages
                    .iter()
                    .map(|message| {
                        let description = if message.succeeded {
                            execution.with_outcome(
                                message.description.clone(),
                                &message.statement,
                                message.outcome,
                            )
                        } else {
                            message.description.clone()
                        };
                        (description, message.statement.clone())
                    })
                    .collect::<Vec<_>>();
                let control = execution.control_message.clone();
                let weak = weak.clone();
                Some(ContextMenu::build(window, cx, move |mut menu, _, _| {
                    menu = menu.header(t("Execution messages · stop on first error"));
                    if let Some((_, statement)) = messages.first() {
                        menu = menu.label(statement.origin.label());
                    }
                    for (description, statement) in messages {
                        if !active {
                            menu = menu.label(description);
                            continue;
                        }
                        let weak = weak.clone();
                        menu = menu.entry(description, None, move |window, cx| {
                            weak.update(cx, |view, cx| view.show_statement(&statement, window, cx))
                                .log_err();
                        });
                    }
                    if let Some(control) = control {
                        menu = menu.label(control);
                    }
                    menu
                }))
            })
            .anchor(gpui::Anchor::TopRight)
    }

    pub(in crate::console) fn result_tabs(&self, cx: &Context<Self>) -> impl IntoElement {
        let execution = &self.execution;
        let busy = self.running.is_some() || self.exporting.is_some() || self.has_drafts();
        let messages = !execution.messages.is_empty() || execution.control_message.is_some();
        let show = !execution.results.is_empty() || messages || execution.script;
        h_flex().when(show, |bar| {
            let mut tabs = h_flex()
                .id("query-result-tabs")
                .track_scroll(&execution.tab_scroll)
                .min_w_0()
                .flex_1()
                .gap_1()
                .overflow_x_scroll();
            for (index, result) in execution.results.iter().enumerate() {
                let id = result.id;
                let origin = &result.statement.origin;
                let stale = !origin.matches(self) || !self.target_active(cx);
                let caption = if stale {
                    format!(
                        "{} · {} · {}",
                        result.label(),
                        t("Snapshot"),
                        origin.label()
                    )
                } else {
                    result.label()
                };
                let tip = format!(
                    "{} · {} · {} · {} ms",
                    origin.label(),
                    result.statement.location(),
                    result.statement.summary(&result.page),
                    result.elapsed
                );
                tabs = tabs.child(
                    Button::new(("result-set", id), caption)
                        .label_size(LabelSize::Small)
                        .when(result.pinned, |button| {
                            button.start_icon(Icon::new(IconName::Pin).size(IconSize::Small))
                        })
                        .toggle_state(Some(index) == execution.current)
                        .selected_style(ButtonStyle::Filled)
                        .tooltip(Tooltip::text(tip))
                        .disabled(busy)
                        .on_click(cx.listener(move |view, _, _, cx| {
                            if view.running.is_none()
                                && let Some(index) = view
                                    .execution
                                    .results
                                    .iter()
                                    .position(|result| result.id == id)
                            {
                                view.select_result(index, cx);
                            }
                        })),
                );
            }
            bar.w_full()
                .min_w_0()
                .px_2()
                .py_0p5()
                .flex_none()
                .gap_1()
                .child(tabs)
                .when_some(execution.started, |bar, started| {
                    let elapsed = started.elapsed().as_secs_f32();
                    bar.child(
                        Label::new(format!("{elapsed:.1} s"))
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                    )
                })
                .when_some(execution.active(), |bar, result| {
                    let id = result.id;
                    let (icon, label) = if result.pinned {
                        (IconName::Unpin, t("Unpin result"))
                    } else {
                        (IconName::Pin, t("Pin result"))
                    };
                    let copy = self.stale_result(cx);
                    let (restore, restore_label) = if copy {
                        (IconName::Copy, t("Copy original SQL"))
                    } else {
                        (IconName::FileCode, t("Go to SQL"))
                    };
                    bar.child(
                        tool("pin-result", icon, label)
                            .disabled(busy)
                            .on_click(cx.listener(move |view, _, _, cx| {
                                if view.running.is_none()
                                    && let Some(result) = view
                                        .execution
                                        .results
                                        .iter_mut()
                                        .find(|result| result.id == id)
                                {
                                    result.pinned = !result.pinned;
                                    cx.notify();
                                }
                            })),
                    )
                    .child(
                        tool("rename-result", IconName::Pencil, t("Rename result…"))
                            .disabled(busy)
                            .on_click(cx.listener(move |view, _, window, cx| {
                                if let Some(result) =
                                    view.execution.active().filter(|result| result.id == id)
                                {
                                    drafts::rename_result(
                                        cx.weak_entity(),
                                        id,
                                        result.label(),
                                        window,
                                        cx,
                                    );
                                }
                            })),
                    )
                    .child(
                        tool("show-result-sql", restore, restore_label)
                            .disabled(busy)
                            .on_click(cx.listener(move |view, _, window, cx| {
                                if let Some(result) =
                                    view.execution.active().filter(|result| result.id == id)
                                {
                                    if copy {
                                        cx.write_to_clipboard(ClipboardItem::new_string(
                                            result.statement.sql.to_string(),
                                        ));
                                    } else {
                                        let statement = result.statement.clone();
                                        view.show_statement(&statement, window, cx);
                                    }
                                }
                            })),
                    )
                    .child(
                        tool("close-result", IconName::Close, t("Close result"))
                            .disabled(busy)
                            .on_click(cx.listener(move |view, _, _, cx| view.close_result(id, cx))),
                    )
                })
                .when(messages, |bar| bar.child(self.message_menu(cx)))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{sqlite_console, wait};
    use super::*;
    use database_core::Grant;
    use gpui::TestAppContext;

    #[gpui::test]
    async fn results_preserve_grid_state_and_sql_and_never_replay_on_restore(
        cx: &mut TestAppContext,
    ) {
        let directory = tempfile::tempdir().expect("isolated database");
        let (console, cx) = sqlite_console(cx, &directory, Grant::None).await;
        let script = "-- headings\nSELECT '名字' AS item;\nSELECT 2 AS item;\nSELECT * FROM missing; SELECT 4";
        console.update_in(cx, |view, window, cx| {
            view.editor
                .update(cx, |editor, cx| editor.set_text(script, window, cx));
            view.run(false, true, window, cx);
        });
        wait(&console, cx, None);
        let first = console.update_in(cx, |view, window, cx| {
            assert!(view.error.is_some());
            assert_eq!(view.execution.results.len(), 2);
            assert_eq!(view.execution.messages.len(), 3);
            let message = view
                .execution
                .messages
                .last()
                .expect("error")
                .statement
                .clone();
            assert_eq!((message.line, message.column), (4, 1));
            view.show_statement(&message, window, cx);
            assert_eq!(view.input(cx).as_deref(), Ok("SELECT * FROM missing"));
            assert!(view.running.is_none());
            view.select_result(0, cx);
            view.selection = Some(Selection::Cell(0, 0));
            let first = view.execution.results.first_mut().expect("first result");
            first.pinned = true;
            let id = first.id;
            view.rename_result(id, Some("查询结果".into()), cx);
            let interaction = view.interaction.entity_id();
            view.select_result(1, cx);
            assert!(view.selection.is_none());
            assert_ne!(view.interaction.entity_id(), interaction);
            view.select_result(0, cx);
            assert!(matches!(view.selection, Some(Selection::Cell(0, 0))));
            assert_eq!(view.interaction.entity_id(), interaction);
            view.run_script("SELECT 3".into(), window, cx);
            id
        });
        wait(&console, cx, None);
        console.update_in(cx, |view, window, cx| {
            let result = view.execution.results.first().expect("pinned result");
            assert_eq!(result.id, first);
            assert_eq!(result.label(), "查询结果");
            let statement = result.statement.clone();
            view.show_statement(&statement, window, cx);
            assert_eq!(view.editor.read(cx).text(cx), script);
            assert_eq!(view.input(cx).as_deref(), Ok("SELECT '名字' AS item"));
            assert!(view.running.is_none());
            view.select_result(0, cx);
            view.close_result(first, cx);
            assert!(
                !view
                    .execution
                    .results
                    .iter()
                    .any(|result| result.id == first)
            );
            assert!(view.running.is_none());
            assert_eq!(view.editor.read(cx).text(cx), script);
        });
    }

    #[gpui::test]
    async fn ordinary_execution_never_includes_adjacent_writes_and_pinned_capacity_is_checked_first(
        cx: &mut TestAppContext,
    ) {
        let directory = tempfile::tempdir().expect("isolated database");
        let (console, cx) = sqlite_console(cx, &directory, Grant::None).await;
        let source = "SELECT 1;\nCREATE TABLE adjacent(id INTEGER);";
        console.update_in(cx, |view, window, cx| {
            view.editor
                .update(cx, |editor, cx| editor.set_text(source, window, cx));
            view.reveal(0..source.len(), window, cx);
            view.run(false, false, window, cx);
            assert!(view.running.is_none());
            assert!(view.error.is_some());
            view.reveal(3..3, window, cx);
            view.run(false, false, window, cx);
        });
        wait(&console, cx, None);
        console.update_in(cx, |view, window, cx| {
            assert!(view.error.is_none());
            assert_eq!(view.execution.results.len(), 1);
            assert_eq!(view.operation, Operation::Query("SELECT 1".into()));
            view.run_script("SELECT 4;".repeat(RESULT_LIMIT), window, cx);
        });
        wait(&console, cx, None);
        console.update_in(cx, |view, window, cx| {
            assert_eq!(view.execution.results.len(), RESULT_LIMIT);
            for result in &mut view.execution.results {
                result.pinned = true;
            }
            view.run_script("CREATE TABLE blocked(id INTEGER)".into(), window, cx);
        });
        wait(&console, cx, None);
        console.read_with(cx, |view, _| {
            assert_eq!(
                view.error.as_deref(),
                Some(t("Close or unpin results before running this script"))
            );
            assert_eq!(view.execution.results.len(), RESULT_LIMIT);
            assert_eq!(view.operation, Operation::Query("SELECT 4".into()));
        });
        assert!(!cx.has_pending_prompt());
    }
}
