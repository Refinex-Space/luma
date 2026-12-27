use super::completion::SqlProvider;
use super::*;
use database_core::{
    SqlAnalysis, SqlDiagnostic, SqlProblem, SqlSymbols, analyze_sql, check_sql_symbols,
    format_sql_script, sql_symbols,
};
use editor::{EditorEvent, HighlightKey};
use gpui::{EntityInputHandler as _, HighlightStyle, Subscription};
use std::{collections::BTreeMap, time::Duration};

pub(super) struct SqlEditor {
    _subscriptions: Subscription,
    analysis: Option<Task<()>>,
    formatting: Option<Task<()>>,
    diagnostic: Option<SqlDiagnostic>,
    revision: Option<(uuid::Uuid, uuid::Uuid)>,
    statements: Vec<Range<usize>>,
    pub(super) completion_owner: std::rc::Rc<()>,
}

pub(super) fn composing(editor: &Entity<Editor>, window: &mut Window, cx: &mut App) -> bool {
    editor.update(cx, |editor, cx| {
        editor.marked_text_range(window, cx).is_some()
    })
}

impl SqlEditor {
    pub(super) fn new(
        editor: &Entity<Editor>,
        panel: &Entity<DatabasePanel>,
        window: &mut Window,
        cx: &mut Context<Console>,
    ) -> Self {
        let edits = cx.subscribe_in(editor, window, |console, _, event, window, cx| {
            if matches!(event, EditorEvent::BufferEdited | EditorEvent::Reparsed(_)) {
                console.refresh_sql(window, cx);
            } else if matches!(event, EditorEvent::SelectionsChanged { .. }) {
                console.highlight_statement(cx);
            }
        });
        let theme = cx.observe_global_in::<theme::GlobalTheme>(window, |console, window, cx| {
            console.refresh_sql(window, cx)
        });
        let metadata = cx.observe_in(panel, window, |console, _, window, cx| {
            let revision = SqlProvider::new(console).revision(cx);
            if console
                .sql
                .as_ref()
                .is_some_and(|sql| sql.revision != revision)
            {
                console.refresh_sql(window, cx);
            }
        });
        Self {
            _subscriptions: Subscription::join(Subscription::join(edits, theme), metadata),
            analysis: None,
            formatting: None,
            diagnostic: None,
            revision: None,
            statements: Vec::new(),
            completion_owner: Default::default(),
        }
    }
}

pub(super) fn statements(engine: Engine, text: &str) -> anyhow::Result<Vec<Range<usize>>> {
    use sqlparser::{
        dialect::{Dialect, MySqlDialect, PostgreSqlDialect, SQLiteDialect},
        tokenizer::{Token, Tokenizer},
    };
    let mut ranges = database_core::sql_statement_ranges(engine, text)?;
    if !text.contains("--") && !text.contains("/*") && !text.contains('#') {
        return Ok(ranges);
    }
    let dialect: &dyn Dialect = match engine {
        Engine::Sqlite => &SQLiteDialect {},
        Engine::Mysql | Engine::Mariadb => &MySqlDialect {},
        Engine::Postgres => &PostgreSqlDialect {},
        _ => anyhow::bail!("SQL dialect unavailable"),
    };
    // Only trim comments outside the statement. Keep interior comments and hints
    // intact for the core safety policy. Formatting must still see every comment.
    for range in &mut ranges {
        let error = || anyhow::anyhow!("Invalid SQL tokens");
        let sql = text.get(range.clone()).ok_or_else(error)?;
        if sql.contains("/*+") {
            continue;
        }
        let tokens = Tokenizer::new(dialect, sql)
            .tokenize_with_location()
            .map_err(|_| error())?;
        let mut code = tokens
            .iter()
            .filter(|token| !matches!(token.token, Token::Whitespace(_)));
        let Some(first) = code.next() else {
            range.end = range.start;
            continue;
        };
        let last = code.next_back().unwrap_or(first);
        let start = navigation::byte_at(sql, first.span.start).ok_or_else(error)?;
        let end = navigation::byte_at(sql, last.span.end).ok_or_else(error)?;
        *range = range.start + start..range.start + end;
    }
    ranges.retain(|range| !range.is_empty());
    anyhow::ensure!(!ranges.is_empty(), "Enter a query");
    Ok(ranges)
}

fn statement_at(text: &str, ranges: &[Range<usize>], offset: usize) -> Option<Range<usize>> {
    if !text.is_char_boundary(offset) {
        return None;
    }
    if let Some(range) = ranges
        .iter()
        .find(|range| range.start <= offset && offset <= range.end)
    {
        text.get(range.clone())?;
        return Some(range.clone());
    }
    // An empty line or the gap after a delimiter is deliberately ambiguous.
    // The position immediately after the final semicolon still belongs to it.
    let last = ranges.last()?;
    if offset > last.end {
        let tail = text.get(last.end..)?;
        if tail
            .strip_prefix(';')
            .unwrap_or(tail)
            .chars()
            .all(|ch| matches!(ch, ' ' | '\t'))
        {
            text.get(last.clone())?;
            return Some(last.clone());
        }
    }
    let first = ranges.first()?;
    text.get(first.clone())?;
    (offset < first.start
        && text
            .get(..first.start)?
            .chars()
            .all(|ch| matches!(ch, ' ' | '\t')))
    .then(|| first.clone())
}

pub(super) fn statement_range(
    engine: Engine,
    text: &str,
    offset: usize,
) -> Result<Range<usize>, &'static str> {
    let ranges = statements(engine, text).map_err(|_| ui::t("Invalid SQL syntax"))?;
    statement_at(text, &ranges, offset).ok_or_else(|| ui::t("Select one statement to run"))
}

struct Input {
    text: String,
    revision: usize,
}

impl Input {
    fn new(editor: &Editor, cx: &App) -> Option<Self> {
        let snapshot = editor.buffer().read(cx).read(cx);
        if snapshot.len().0 > MAX_CELL {
            return None;
        }
        Some(Self {
            text: snapshot.text(),
            revision: snapshot.edit_count(),
        })
    }

    fn current(&self, editor: &Editor, cx: &App) -> bool {
        let snapshot = editor.buffer().read(cx).read(cx);
        snapshot.edit_count() == self.revision
            && snapshot.len().0 == self.text.len()
            && snapshot.text() == self.text
    }
}

fn marker(text: &str, range: Range<usize>) -> Option<Range<usize>> {
    text.get(range.clone())?;
    if !range.is_empty() {
        return Some(range);
    }
    if let Some(next) = text.get(range.start..)?.chars().next() {
        return Some(range.start..range.start + next.len_utf8());
    }
    let (previous, _) = text.char_indices().next_back()?;
    Some(previous..text.len())
}

fn clear(editor: &mut Editor, cx: &mut Context<Editor>) {
    editor.clear_highlights_with(
        &mut |key| matches!(key, HighlightKey::ConsoleAnsiHighlight(_)),
        cx,
    );
}

fn decorate(editor: &mut Editor, text: &str, result: &SqlAnalysis, cx: &mut Context<Editor>) {
    clear(editor, cx);
    let snapshot = editor.buffer().read(cx).snapshot(cx);
    let anchors = |range: Range<usize>| {
        snapshot.anchor_after(MultiBufferOffset(range.start))
            ..snapshot.anchor_before(MultiBufferOffset(range.end))
    };
    // A loaded SQL grammar owns token styling. The dialect parser still supplies diagnostics.
    if !editor
        .language_at(MultiBufferOffset(0), cx)
        .is_some_and(|language| language.grammar().is_some())
    {
        let mut groups = BTreeMap::<_, Vec<_>>::new();
        for (range, name) in &result.highlights {
            if !range.is_empty() && text.get(range.clone()).is_some() {
                groups
                    .entry(*name)
                    .or_default()
                    .push(anchors(range.clone()));
            }
        }
        for (index, (name, spans)) in groups.into_iter().enumerate() {
            let style = cx.theme().syntax().style_for_name(name).unwrap_or_else(|| {
                let color = match name {
                    "keyword" | "function" | "type" => Color::Accent,
                    "string" => Color::Success,
                    "number" | "boolean" => Color::Warning,
                    "comment" => Color::Muted,
                    _ => Color::Default,
                };
                HighlightStyle {
                    color: Some(color.color(cx)),
                    ..Default::default()
                }
            });
            editor.highlight_text(
                HighlightKey::ConsoleAnsiHighlight(index + 1),
                spans,
                style,
                cx,
            );
        }
    }
}

impl Console {
    fn highlight_statement(&self, cx: &mut Context<Self>) {
        let Some(sql) = self.sql.as_ref() else { return };
        self.editor.update(cx, |editor, cx| {
            let key = HighlightKey::ConsoleAnsiHighlight(0);
            editor.clear_background_highlights(key, cx);
            if sql.statements.is_empty() || editor.selections.count() != 1 {
                return;
            }
            let display = editor.display_snapshot(cx);
            let snapshot = display.buffer_snapshot();
            let selection = editor.selections.newest::<MultiBufferOffset>(&display);
            if selection.is_empty()
                && snapshot.len().0 <= MAX_CELL
                && let Some(range) =
                    statement_at(&snapshot.text(), &sql.statements, selection.head().0)
            {
                let anchors = snapshot.anchor_after(MultiBufferOffset(range.start))
                    ..snapshot.anchor_before(MultiBufferOffset(range.end));
                editor.highlight_background(
                    key,
                    &[anchors],
                    |_, theme| theme.colors().text_accent.opacity(0.07),
                    cx,
                );
            }
        });
    }

    pub(super) fn refresh_sql(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let provider = SqlProvider::new(self);
        let revision = provider.revision(cx);
        let definition = self.is_definition();
        // Old diagnostic anchors expand into new text while the next analysis is debounced.
        if !self.navigation.issues.is_empty() {
            self.issues(Vec::new(), true, cx);
        }
        let Some(sql) = &mut self.sql else {
            return;
        };
        sql.revision = revision;
        sql.analysis = None;
        sql.diagnostic = None;
        sql.statements.clear();
        self.editor.update(cx, |editor, cx| {
            editor.clear_background_highlights(HighlightKey::ConsoleAnsiHighlight(0), cx);
        });
        self.navigation.symbols = SqlSymbols::default();
        self.navigation.clear_references();
        let engine = self.source.engine;
        let Some(input) = Input::new(self.editor.read(cx), cx) else {
            self.editor.update(cx, clear);
            self.issues(
                vec![SqlProblem {
                    message: "Request exceeds the 16 KiB limit",
                    range: 0..0,
                    name: String::new(),
                    suggestion: None,
                }],
                true,
                cx,
            );
            return;
        };
        if input.text.trim().is_empty() {
            self.editor.update(cx, clear);
            cx.notify();
            return;
        }
        let delay = cx.background_executor().timer(Duration::from_millis(140));
        sql.analysis = Some(cx.spawn_in(window, async move |this, cx| {
            delay.await;
            let (input, result, mut symbols, ranges) = cx
                .background_spawn(async move {
                    let result = analyze_sql(engine, &input.text);
                    let symbols = sql_symbols(engine, &input.text);
                    let ranges = if definition {
                        Vec::new()
                    } else {
                        statements(engine, &input.text).unwrap_or_default()
                    };
                    (input, result, symbols, ranges)
                })
                .await;
            let ready = this
                .update(cx, |this, cx| {
                    if !input.current(this.editor.read(cx), cx) || provider.revision(cx) != revision
                    {
                        return false;
                    }
                    this.editor
                        .update(cx, |editor, cx| decorate(editor, &input.text, &result, cx));
                    let diagnostic = result.diagnostic.filter(|_| !definition);
                    let issues = diagnostic
                        .iter()
                        .map(|error| SqlProblem {
                            message: error.message,
                            range: marker(&input.text, error.range.clone())
                                .unwrap_or(error.range.clone()),
                            name: String::new(),
                            suggestion: None,
                        })
                        .collect();
                    if let Some(sql) = &mut this.sql {
                        sql.diagnostic = diagnostic;
                        sql.statements = ranges;
                    }
                    this.highlight_statement(cx);
                    this.navigation.symbols = symbols.clone();
                    this.issues(issues, true, cx);
                    !definition && revision.is_some() && !symbols.tables.is_empty()
                })
                .log_err()
                .unwrap_or(false);
            if !ready {
                return;
            }
            let Some(catalog) = provider.catalog(revision, cx).await.log_err() else {
                return;
            };
            let Some(columns) = provider
                .columns(revision, &catalog.tables, symbols.tables.clone(), cx)
                .await
                .log_err()
            else {
                return;
            };
            let (symbols, problems) = cx
                .background_spawn(async move {
                    let problems = check_sql_symbols(
                        engine,
                        &mut symbols,
                        &catalog.tables,
                        catalog.complete,
                        &columns,
                    );
                    (symbols, problems)
                })
                .await;
            this.update(cx, |this, cx| {
                if input.current(this.editor.read(cx), cx) && provider.revision(cx) == revision {
                    this.navigation.symbols = symbols;
                    this.issues(problems, false, cx);
                }
            })
            .log_err();
        }));
        cx.notify();
    }

    fn format(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(sql) = &mut self.sql else {
            return;
        };
        let Some(input) = Input::new(self.editor.read(cx), cx) else {
            return;
        };
        let engine = self.source.engine;
        let task = cx.background_spawn(async move {
            let formatted = format_sql_script(engine, &input.text);
            (input, formatted)
        });
        sql.formatting = Some(cx.spawn_in(window, async move |this, cx| {
            let (input, formatted) = task.await;
            this.update_in(cx, |this, window, cx| {
                let Some(sql) = &mut this.sql else {
                    return;
                };
                sql.formatting = None;
                cx.notify();
                if !input.current(this.editor.read(cx), cx) {
                    return;
                }
                match formatted {
                    Ok(formatted) => {
                        if formatted != input.text {
                            this.editor.update(cx, |editor, cx| {
                                editor.finalize_last_transaction(cx);
                                // A whole-buffer replacement moves the top anchor to EOF.
                                let position = editor.scroll_position(cx);
                                editor.set_text(formatted, window, cx);
                                editor.set_scroll_position(position, window, cx);
                                editor.request_autoscroll(editor::scroll::Autoscroll::fit(), cx);
                                editor.finalize_last_transaction(cx);
                            });
                        }
                        this.editor.focus_handle(cx).focus(window, cx);
                    }
                    Err(diagnostic) => {
                        sql.analysis = None;
                        let issue = SqlProblem {
                            message: diagnostic.message,
                            range: diagnostic.range.clone(),
                            name: String::new(),
                            suggestion: None,
                        };
                        sql.diagnostic = Some(diagnostic);
                        this.issues(vec![issue], true, cx);
                    }
                }
            })
            .log_err();
        }));
        cx.notify();
    }

    pub(super) fn sql_tools(&self, cx: &Context<Self>) -> impl IntoElement {
        let busy = self.running.is_some() || self.has_drafts();
        h_flex().gap_1().child(
            tool("format-sql", IconName::TextWrap, ui::t("Format SQL"))
                .disabled(
                    busy || self.sql.as_ref().is_none_or(|sql| sql.formatting.is_some())
                        || self.editor.read(cx).is_empty(cx)
                        || self.editor.read(cx).buffer().read(cx).len(cx).0 > MAX_CELL,
                )
                .on_click(cx.listener(|this, _, window, cx| this.format(window, cx))),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursor_preview_does_not_infer_execution_across_comments_or_blank_lines() {
        let sql =
            "-- title;\nSELECT '名字';\n\n/* marker ; */ DELETE FROM books WHERE id=2;\n-- end;";
        let ranges = statements(Engine::Sqlite, sql).expect("script");
        assert_eq!(ranges.len(), 2);
        assert!(statement_range(Engine::Sqlite, sql, 0).is_err());
        assert!(statement_range(Engine::Sqlite, sql, sql.len()).is_err());
        assert!(
            statement_range(Engine::Sqlite, sql, sql.find("marker").expect("comment")).is_err()
        );
        assert!(statement_range(Engine::Sqlite, sql, sql.find("\n\n").expect("gap") + 1).is_err());
        let range =
            statement_range(Engine::Sqlite, sql, sql.find("名").expect("utf8")).expect("select");
        assert_eq!(sql.get(range), Some("SELECT '名字'"));
        let postgres = "SELECT $body$one; two$body$; SELECT 9";
        assert_eq!(
            statements(Engine::Postgres, postgres)
                .expect("dollar string")
                .len(),
            2
        );
    }

    #[test]
    fn highlights_an_unfinished_input_without_splitting_utf8() {
        assert_eq!(marker("数据", 6..6), Some(3..6));
        assert_eq!(marker("数据", 0..0), Some(0..3));
        assert_eq!(marker("数据", 1..4), None);
        assert_eq!(marker("", 0..0), None);
    }

    #[test]
    fn literal_values_are_never_column_references() {
        let sql = "SELECT * FROM def_user WHERE NATIVE_NAME = '李尧'; -- missing";
        let columns = BTreeMap::from([(
            "def_user".into(),
            vec![("native_name".into(), "TEXT".into())],
        )]);
        for engine in [
            Engine::Mysql,
            Engine::Mariadb,
            Engine::Sqlite,
            Engine::Postgres,
        ] {
            for (name, expected) in [("NATIVE_NAME", None), ("NATIVE_NAM", Some("NATIVE_NAM"))] {
                let text = sql.replace("NATIVE_NAME", name);
                assert_eq!(analyze_sql(engine, &text).diagnostic, None, "{engine:?}");
                let mut symbols = sql_symbols(engine, &text);
                let problems =
                    check_sql_symbols(engine, &mut symbols, &["def_user".into()], true, &columns);
                let ranges = problems
                    .iter()
                    .filter_map(|issue| text.get(issue.range.clone()))
                    .collect::<Vec<_>>();
                assert_eq!(
                    ranges,
                    expected.into_iter().collect::<Vec<_>>(),
                    "{engine:?}"
                );
            }
        }
    }
}

#[cfg(test)]
mod window_tests {
    use super::*;
    use crate::{Connection, Saved, add_to_workspace, tests::Audit};
    use database_core::{Actor, Grant, Request, Session};
    use gpui::TestAppContext;
    use gpui_tokio::Tokio;
    use settings::SettingsStore;
    use uuid::Uuid;
    use zeroize::Zeroizing;

    async fn finish_analysis(console: &Entity<Console>, cx: &mut gpui::VisualTestContext) {
        cx.run_until_parked();
        cx.executor().advance_clock(Duration::from_millis(200));
        cx.run_until_parked();
        if let Some(task) = console.update(cx, |console, _| console.sql.as_mut()?.analysis.take()) {
            task.await;
        }
        cx.run_until_parked();
    }

    async fn exercise_quick_fix(
        console: &Entity<Console>,
        editor: &Entity<Editor>,
        cx: &mut gpui::VisualTestContext,
    ) {
        let typo = "SELECT titel FROM books";
        let other = "SELECT tille FROM books";
        editor.update_in(cx, |editor, window, cx| editor.set_text(typo, window, cx));
        finish_analysis(console, cx).await;
        let old = console
            .read_with(cx, |console, _| console.navigation.fix_input.clone())
            .expect("field name suggestion");
        console.update_in(cx, |console, window, cx| {
            console
                .editor
                .update(cx, |editor, _| editor.set_read_only(true));
            console.apply_fix(&old, 0, window, cx);
            assert_eq!(console.editor.read(cx).text(cx), typo);
            console
                .editor
                .update(cx, |editor, _| editor.set_read_only(false));
            let operation =
                std::mem::replace(&mut console.operation, Operation::Routine("books".into()));
            console.apply_fix(&old, 0, window, cx);
            assert_eq!(console.editor.read(cx).text(cx), typo);
            console.operation = operation;
            console
                .editor
                .update(cx, |editor, cx| editor.set_text(other, window, cx));
            console.apply_fix(&old, 0, window, cx);
            assert_eq!(console.editor.read(cx).text(cx), other);
            console
                .editor
                .update(cx, |editor, cx| editor.set_text(typo, window, cx));
            console.apply_fix(&old, 0, window, cx);
            assert_eq!(console.editor.read(cx).text(cx), typo);
        });
        finish_analysis(console, cx).await;
        console.update_in(cx, |console, window, cx| {
            console.apply_fix(&old, 0, window, cx);
            assert_eq!(console.editor.read(cx).text(cx), typo);
            console.navigation.show_issues = true;
            cx.notify();
        });
        if cfg!(debug_assertions) {
            for _ in 0..3 {
                cx.update(|window, cx| {
                    window.draw(cx).clear(cx);
                    window.simulate_next_frame(cx);
                });
                cx.run_until_parked();
            }
            let apply = cx
                .debug_bounds("sql-quick-fix-0")
                .expect("Apply Quick Fix button");
            cx.simulate_click(apply.center(), gpui::Modifiers::none());
        } else {
            console.update_in(cx, |console, window, cx| {
                let current = console
                    .navigation
                    .fix_input
                    .clone()
                    .expect("current field suggestion");
                console.apply_fix(&current, 0, window, cx);
            });
        }
        cx.run_until_parked();
        assert_eq!(
            editor.read_with(cx, |editor, cx| editor.text(cx)),
            "SELECT title FROM books"
        );
        assert!(console.read_with(cx, |console, _| console.running.is_none()
            && console.page.is_none()));
        assert!(!cx.has_pending_prompt());
        editor.update_in(cx, |editor, window, cx| {
            editor.undo(&editor::actions::Undo, window, cx)
        });
        assert_eq!(editor.read_with(cx, |editor, cx| editor.text(cx)), typo);
        console.update(cx, |console, cx| {
            console.navigation.show_issues = false;
            cx.notify();
        });
    }

    #[gpui::test]
    async fn sql_editor_uses_live_columns_and_rejects_stale_analysis(cx: &mut TestAppContext) {
        let directory = tempfile::tempdir().expect("SQL fixture directory");
        let file = directory.path().join("completion.sqlite");
        std::fs::File::create_new(&file).expect("SQL fixture file");
        let audit = directory.path().join("audit.log");
        let source = Source {
            id: Uuid::new_v4(),
            route: Default::default(),
            name: "Local".into(),
            engine: Engine::Sqlite,
            database: file.to_string_lossy().into_owned(),
            port: 0,
            host: String::new(),
            user: String::new(),
            tls: false.into(),
            ca_cert: String::new(),
            production: false,
            read_only: false,
        };
        cx.executor().allow_parking();
        cx.update(|cx| {
            let settings = SettingsStore::test(cx);
            cx.set_global(settings);
            cx.set_global(db::AppDatabase::test_new());
            cx.set_global(Audit(audit.clone()));
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            editor::init(cx);
            gpui_tokio::init(cx);
        });
        let session = Session::new(source.clone(), Grant::None);
        let fixture = session.clone();
        let catalog = cx
            .update(|cx| {
                Tokio::spawn_result(cx, async move {
                    let create = Operation::Query(
                        "CREATE TABLE books (id INTEGER PRIMARY KEY, title TEXT NOT NULL)".into(),
                    );
                    Request::prepare(fixture.clone(), Actor::User, create, audit.clone())
                        .await?
                        .execute(Zeroizing::default(), true)
                        .await?;
                    for table in ["authors", "editions", "orders", "shops"] {
                        Request::prepare(
                            fixture.clone(),
                            Actor::User,
                            Operation::Query(format!(
                                "CREATE TABLE {table} (id INTEGER PRIMARY KEY, {table}_name TEXT)"
                            )),
                            audit.clone(),
                        )
                        .await?
                        .execute(Zeroizing::default(), true)
                        .await?;
                    }
                    Request::prepare(
                        fixture,
                        Actor::User,
                        Operation::Catalog {
                            filter: "shops".into(),
                            cursor: 0,
                        },
                        audit,
                    )
                    .await?
                    .execute(Zeroizing::default(), false)
                    .await
                })
            })
            .await
            .expect("create and inspect SQL fixture");

        let project = project::Project::test(fs::FakeFs::new(cx.executor()), [], cx).await;
        let (multi, cx) = cx
            .add_window_view(|window, cx| workspace::MultiWorkspace::test_new(project, window, cx));
        let workspace = multi.read_with(cx, |multi, _| multi.workspace().clone());
        workspace.update_in(cx, add_to_workspace);
        cx.run_until_parked();
        let panel = workspace
            .read_with(cx, |workspace, cx| workspace.panel::<DatabasePanel>(cx))
            .expect("database panel");
        panel.update(cx, |panel, _| {
            panel.sources.push(Saved {
                source: source.clone(),
                credential: false,
                group: String::new(),
            });
            panel.connections.insert(
                source.id,
                Connection {
                    columns: Default::default(),
                    revision: Uuid::new_v4(),
                    session,
                    page: catalog,
                    filter: "shops".into(),
                },
            );
        });
        assert_eq!(
            panel.read_with(cx, |panel, _| panel.object_names(&source)),
            vec!["shops".to_string()]
        );
        let full = cx
            .update(|window, cx| DatabasePanel::catalog(panel.clone(), source.clone(), window, cx))
            .await
            .expect("unfiltered catalog");
        assert_eq!(full.rows.len(), 5);
        let repeated = cx
            .update(|window, cx| DatabasePanel::catalog(panel.clone(), source.clone(), window, cx))
            .await
            .expect("cached catalog");
        assert!(Arc::ptr_eq(&full, &repeated));
        let columns = cx
            .update(|window, cx| {
                DatabasePanel::columns(panel.clone(), source.clone(), "books".into(), window, cx)
            })
            .await
            .expect("load real column types");
        assert!(
            columns
                .iter()
                .any(|(name, ty)| name == "title" && ty.contains("TEXT"))
        );
        cx.update(|window, cx| {
            open(
                panel,
                source,
                Operation::Query("SELECT b FROM books b".into()),
                None,
                window,
                cx,
            )
        });
        cx.run_until_parked();
        let console = workspace
            .read_with(cx, |workspace, cx| workspace.active_item_as::<Console>(cx))
            .expect("console item");
        let editor = console.read_with(cx, |console, _| console.editor.clone());
        cx.focus(&editor);
        editor.update_in(cx, |editor, window, cx| {
            let position = MultiBufferOffset("SELECT b".len());
            editor.change_selections(Default::default(), window, cx, |selections| {
                selections.select_ranges([position..position])
            });
        });
        cx.simulate_input(".");
        cx.run_until_parked();
        let completions = editor
            .read_with(cx, |editor, _| editor.current_completions())
            .expect("automatic alias completions");
        assert!(completions.iter().any(|item| item.new_text == "title"
            && item.label.text.contains("TEXT")
            && item.label.text.contains("books")));
        assert!(
            completions
                .iter()
                .filter(|item| item.new_text == "title")
                .all(|item| item
                    .label
                    .runs
                    .iter()
                    .all(|(span, _)| span.end <= item.label.filter_range.end)),
            "Avoid further dimming the Editor's muted detail text"
        );
        editor.update_in(cx, |editor, window, cx| {
            editor.set_text("SELECT * FROM bo", window, cx);
            let end = editor.buffer().read(cx).len(cx);
            editor.change_selections(Default::default(), window, cx, |selections| {
                selections.select_ranges([end..end])
            });
            editor.show_completions(&editor::actions::ShowCompletions, window, cx);
        });
        cx.run_until_parked();
        let completions = editor
            .read_with(cx, |editor, _| editor.current_completions())
            .expect("manual table completions");
        assert!(completions.iter().any(|item| item.new_text == "books"));
        editor.update_in(cx, |editor, window, cx| {
            editor.set_text("SELECT (", window, cx)
        });
        cx.run_until_parked();
        cx.executor().advance_clock(Duration::from_millis(200));
        cx.run_until_parked();
        assert!(console.read_with(cx, |console, _| {
            console
                .sql
                .as_ref()
                .is_some_and(|state| state.diagnostic.is_some())
        }));
        editor.update_in(cx, |editor, window, cx| {
            editor.set_text("select id from books", window, cx)
        });
        console.update_in(cx, |console, window, cx| console.format(window, cx));
        cx.run_until_parked();
        cx.executor().advance_clock(Duration::from_millis(200));
        cx.run_until_parked();
        assert_eq!(
            editor.read_with(cx, |editor, cx| editor.text(cx)),
            "SELECT id\nFROM books"
        );
        assert!(editor.read_with(cx, |editor, cx| {
            editor
                .text_highlights(HighlightKey::ConsoleAnsiHighlight(1), cx)
                .is_some()
        }));
        assert!(console.read_with(cx, |console, _| {
            console
                .sql
                .as_ref()
                .is_some_and(|state| state.diagnostic.is_none())
        }));
        console.update_in(cx, |console, window, cx| {
            console
                .editor
                .update(cx, |editor, cx| editor.set_text("select 1", window, cx));
            console.format(window, cx);
            console
                .editor
                .update(cx, |editor, cx| editor.set_text("select 2", window, cx));
        });
        cx.run_until_parked();
        assert_eq!(
            editor.read_with(cx, |editor, cx| editor.text(cx)),
            "select 2"
        );
        editor.update_in(cx, |editor, window, cx| {
            editor.set_text(
                "select id from books where id=1; select id from books where id=2;",
                window,
                cx,
            );
            editor.set_scroll_position(point(0., 0.), window, cx);
        });
        console.update_in(cx, |console, window, cx| console.format(window, cx));
        cx.run_until_parked();
        editor.update(cx, |editor, cx| {
            assert_eq!(editor.text(cx).lines().count(), 7);
            assert_eq!(editor.scroll_position(cx).y, 0.);
        });
        // A read-only connection forbids writes to the database, not edits to a local draft.
        console.update(cx, |console, cx| {
            let original = console.source.read_only;
            console.source.read_only = true;
            assert!(console.can_fix(cx));
            console.source.read_only = original;
        });
        exercise_quick_fix(&console, &editor, cx).await;
        let issue_count = |cx: &gpui::VisualTestContext| {
            editor.read_with(cx, |editor, cx| {
                editor
                    .buffer()
                    .read(cx)
                    .as_singleton()
                    .expect("SQL buffer")
                    .read(cx)
                    .buffer_diagnostics(None)
                    .len()
            })
        };
        editor.update_in(cx, |editor, window, cx| {
            editor.set_text("SELECT * FROM books WHERE title = '李尧", window, cx);
        });
        finish_analysis(&console, cx).await;
        assert_eq!(issue_count(cx), 1);
        editor.update_in(cx, |editor, window, cx| {
            editor.set_text("SELECT * FROM books WHERE title = '李尧';", window, cx);
        });
        cx.run_until_parked();
        assert_eq!(issue_count(cx), 0, "an old diagnostic survived the edit");
        finish_analysis(&console, cx).await;
        assert_eq!(issue_count(cx), 0);
        for (query, expected) in [
            (
                "SELECT id, b.titel FROM books b JOIN shops s ON b.id=s.id",
                2,
            ),
            ("SELECT id FROM boooks", 1),
            (
                "SELECT shops_name FROM books, authors, editions, orders, shops",
                0,
            ),
            (
                "WITH x AS (SELECT id AS book_id FROM books) SELECT x.book_id FROM x",
                0,
            ),
            ("SELECT title FROM books WHERE title IS NOT NULL", 0),
        ] {
            editor.update_in(cx, |editor, window, cx| editor.set_text(query, window, cx));
            finish_analysis(&console, cx).await;
            let diagnostics = editor.read_with(cx, |editor, cx| {
                editor
                    .buffer()
                    .read(cx)
                    .as_singleton()
                    .expect("SQL buffer")
                    .read(cx)
                    .buffer_diagnostics(None)
                    .into_iter()
                    .map(|entry| entry.diagnostic.message.as_str().to_string())
                    .collect::<Vec<_>>()
            });
            assert_eq!(diagnostics.len(), expected, "{query}: {diagnostics:?}");
        }
        let cached_count = console.read_with(cx, |console, cx| {
            console
                .panel
                .read(cx)
                .connections
                .get(&console.source.id)
                .map(|connection| connection.columns.len())
        });
        assert_eq!(cached_count, Some(5), "All five tables were inspected");
        editor.update_in(cx, |editor, window, cx| {
            let position = MultiBufferOffset(9);
            editor.change_selections(Default::default(), window, cx, |selections| {
                selections.select_ranges([position..position])
            });
        });
        cx.focus(&editor);
        cx.dispatch_action(FindReferences);
        cx.run_until_parked();
        assert_eq!(
            console.read_with(cx, |console, _| console.navigation.references.len()),
            2
        );
        cx.dispatch_action(GoToDefinition);
        cx.run_until_parked();
        let definition = workspace
            .read_with(cx, |workspace, cx| workspace.active_item_as::<Console>(cx))
            .expect("definition console");
        if let Some(task) = definition.update(cx, |console, _| console.running.take()) {
            task.await;
        }
        assert!(definition.read_with(cx, |console, _| console.operation
            == Operation::Describe("books".into())
            && matches!(console.selection, Some(Selection::Cell(_, 1)))));
    }
    #[cfg(target_os = "macos")]
    #[test]
    #[ignore = "requires macOS Metal and VISUAL_TEST_OUTPUT_DIR"]
    fn database_search_visual_editor() -> anyhow::Result<()> {
        use crate::search::visual::{capture, click, pump};
        use anyhow::{Context as _, ensure};
        use assets::Assets;
        use gpui::{HeadlessAppContext, MouseButton, size};

        let output = std::path::PathBuf::from(std::env::var("VISUAL_TEST_OUTPUT_DIR")?);
        std::fs::create_dir_all(&output)?;
        let directory = tempfile::tempdir()?;
        let file = directory.path().join("team.sqlite");
        std::fs::File::create_new(&file)?;
        let source = Source {
            id: Uuid::new_v4(),
            name: "Team".into(),
            engine: Engine::Sqlite,
            database: file.to_string_lossy().into_owned(),
            port: 0,
            host: String::new(),
            user: String::new(),
            tls: false.into(),
            ca_cert: String::new(),
            production: false,
            read_only: false,
            route: Default::default(),
        };
        ui::i18n::init(ui::i18n::Locale::SimplifiedChinese);
        let mut cx = HeadlessAppContext::with_platform(
            Arc::new(gpui_apple::AppleTextSystem::new()),
            Arc::new(Assets),
            || {
                Ok(Some(Box::new(
                    gpui_apple::metal_renderer::MetalHeadlessRenderer::new()?,
                )))
            },
        );
        cx.allow_parking();
        let audit = directory.path().join("audit.log");
        let app = cx.update(|cx| {
            Assets.load_fonts(cx)?;
            cx.set_global(db::AppDatabase::test_new());
            cx.set_global(Audit(audit.clone()));
            let app = workspace::AppState::test(cx);
            gpui_tokio::init(cx);
            editor::init(cx);
            anyhow::Ok(app)
        })?;
        let session = Session::new(source.clone(), Grant::None);
        let seed = session.clone();
        let setup = cx.update(|cx| Tokio::spawn_result(cx, async move {
            for statement in [
                "CREATE TABLE def_user (id INTEGER PRIMARY KEY, native_name TEXT, department TEXT, code TEXT, credits INTEGER, city TEXT, note TEXT)",
                "INSERT INTO def_user VALUES
                    (101, '李尧', 'Engineering', '0012', 7290, 'Shanghai', NULL),
                    (102, 'Lin', 'Design', '0035', 100, 'Tokyo', 'Design systems'),
                    (103, 'Mina', 'Operations', '1012', 12399, 'Singapore', ''),
                    (104, '祁雨', 'Data', '0010', -90, 'Beijing', 'Risk analysis'),
                    (105, 'Sam', 'Marketing', '2037', 25, 'Paris', NULL),
                    (106, 'James', 'Engineering', '2064', 721, 'London', 'Developer tools'),
                    (107, '汪明', 'Support', '0109', 0, 'Wuhan', NULL)",
            ] {
                Request::prepare(seed.clone(), Actor::User, Operation::Query(statement.into()), audit.clone())
                    .await?.execute(Zeroizing::default(), true).await?;
            }
            Ok(())
        }));
        cx.foreground_executor().block_test(setup)?;
        let window = cx.open_window(size(px(960.), px(640.)), |window, cx| {
            let project = project::Project::local(
                app.client.clone(),
                app.managed_resources.clone(),
                app.user_store.clone(),
                app.languages.clone(),
                app.fs.clone(),
                None,
                project::LocalProjectFlags {
                    init_worktree_trust: false,
                    ..Default::default()
                },
                cx,
            );
            let workspace = cx.new(|cx| workspace::Workspace::new(None, project, app, window, cx));
            cx.new(|cx| workspace::MultiWorkspace::new(workspace, window, cx))
        })?;
        let query = "SELECT * FROM def_user WHERE NATIVE_NAME = '李尧';";
        let workspace = window.update(&mut cx, |multi, window, cx| {
            let workspace = multi.workspace().clone();
            workspace.update(cx, |workspace, cx| add_to_workspace(workspace, window, cx));
            workspace
        })?;
        cx.run_until_parked();
        let panel = workspace
            .read_with(&cx, |workspace, cx| workspace.panel::<DatabasePanel>(cx))
            .context("Missing database panel")?;
        cx.update_window(window.into(), |_, window, cx| {
            panel.update(cx, |state, _| {
                state.sources.push(Saved {
                    source: source.clone(),
                    credential: false,
                    group: String::new(),
                });
                state.connections.insert(
                    source.id,
                    Connection {
                        columns: Default::default(),
                        revision: Uuid::new_v4(),
                        session,
                        page: Page::default(),
                        filter: String::new(),
                    },
                );
            });
            open(
                panel,
                source,
                Operation::Query(format!("{query}\n\nSELECT * FROM def_user ORDER BY id;")),
                None,
                window,
                cx,
            );
        })?;
        cx.run_until_parked();
        let console = workspace
            .read_with(&cx, |workspace, cx| workspace.active_item_as::<Console>(cx))
            .context("Missing console")?;
        cx.update_window(window.into(), |_, window, cx| {
            console.update(cx, |view, cx| {
                view.run_script("SELECT * FROM def_user ORDER BY id;".into(), window, cx)
            });
        })?;
        cx.advance_clock(Duration::from_millis(200));
        pump(&mut cx, |cx| {
            let view = console.read(cx);
            view.running.is_none() && !view.navigation.symbols.tables.is_empty()
        })?;
        let editor = console.read_with(&cx, |view, _| view.editor.clone());
        ensure!(
            console.read_with(&cx, |view, _| view.navigation.issues.is_empty()
                && view.page.as_ref().is_some_and(|page| page.rows.len() == 7))
        );
        capture(&mut cx, window.into(), &output, "grid")?;
        let bounds = editor
            .read_with(&cx, |editor, _| editor.last_bounds().copied())
            .context("SQL editor bounds")?;
        click(
            &mut cx,
            window.into(),
            512.,
            f32::from(bounds.bottom()) + 139.,
            MouseButton::Left,
        )?;
        ensure!(console.read_with(&cx, |view, _| matches!(
            view.selection,
            Some(Selection::Cell(..))
        )));
        capture(&mut cx, window.into(), &output, "grid-selection")?;
        cx.update_window(window.into(), |_, window, cx| {
            editor.focus_handle(cx).focus(window, cx);
            editor.update(cx, |editor, cx| {
                editor.change_selections(Default::default(), window, cx, |selections| {
                    selections.select_ranges([MultiBufferOffset(0)..MultiBufferOffset(query.len())])
                });
            });
        })?;
        cx.run_until_parked();
        click(
            &mut cx,
            window.into(),
            f32::from(bounds.left()) + 160.,
            f32::from(bounds.top()) + 10.,
            MouseButton::Right,
        )?;
        capture(&mut cx, window.into(), &output, "selection-menu")?;
        ensure!(editor.read_with(&cx, |editor, _| editor.has_mouse_context_menu()));
        Ok(())
    }

    #[gpui::test]
    #[ignore = "requires the isolated PostgreSQL instance from script/test-database.mjs --ui"]
    async fn live_postgres_routine_navigation(cx: &mut TestAppContext) {
        use credentials_provider::test_support::FakeCredentialsProvider;
        use std::env;
        let directory = tempfile::tempdir().expect("audit directory");
        let audit = directory.path().join("routine-audit.log");
        let source = Source {
            id: Uuid::new_v4(),
            name: "Routine test".into(),
            engine: Engine::Postgres,
            host: "127.0.0.1".into(),
            port: env::var("LUMA_DATABASE_TEST_POSTGRES_PORT")
                .expect("temporary PostgreSQL port")
                .parse()
                .expect("port"),
            database: "luma".into(),
            user: "luma".into(),
            tls: false.into(),
            ca_cert: String::new(),
            production: false,
            read_only: true,
            route: Default::default(),
        };
        let credentials = Arc::new(FakeCredentialsProvider::default());
        credentials.state.lock().keys.insert(
            source.credential_key(),
            env::var("LUMA_DATABASE_TEST_PASSWORD")
                .expect("temporary credential")
                .into_bytes(),
        );
        cx.executor().allow_parking();
        cx.update(|cx| {
            let settings = SettingsStore::test(cx);
            cx.set_global(settings);
            cx.set_global(db::AppDatabase::test_new());
            cx.set_global(Audit(audit));
            cx.set_global(zed_credentials_provider::ZedCredentialsProvider(
                credentials.clone(),
            ));
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            editor::init(cx);
            gpui_tokio::init(cx);
        });
        let project = project::Project::test(fs::FakeFs::new(cx.executor()), [], cx).await;
        let (multi, cx) = cx
            .add_window_view(|window, cx| workspace::MultiWorkspace::test_new(project, window, cx));
        let workspace = multi.read_with(cx, |multi, _| multi.workspace().clone());
        workspace.update_in(cx, add_to_workspace);
        cx.run_until_parked();
        let panel = workspace
            .read_with(cx, |workspace, cx| workspace.panel::<DatabasePanel>(cx))
            .expect("panel");
        panel.update(cx, |panel, _| {
            panel.sources.push(Saved {
                source: source.clone(),
                credential: true,
                group: String::new(),
            });
            panel.connections.insert(
                source.id,
                Connection {
                    columns: Default::default(),
                    revision: Uuid::new_v4(),
                    session: Session::new(source.clone(), Grant::None),
                    page: Page::default(),
                    filter: String::new(),
                },
            );
        });
        let seeded = env::var_os("LUMA_DATABASE_TEST_ROUTINES").is_some();
        let name = if seeded {
            "demo_target"
        } else {
            "nonexistent_routine_6819"
        };
        cx.update(|window, cx| {
            open(
                panel.clone(),
                source.clone(),
                Operation::Query(format!("CALL {name}();")),
                None,
                window,
                cx,
            )
        });
        cx.run_until_parked();
        let console = workspace
            .read_with(cx, |workspace, cx| workspace.active_item_as::<Console>(cx))
            .expect("console");
        let editor = console.read_with(cx, |console, _| console.editor.clone());
        cx.focus(&editor);
        editor.update_in(cx, |editor, window, cx| {
            let start = MultiBufferOffset(7);
            editor.change_selections(Default::default(), window, cx, |selections| {
                selections.select_ranges([start..start])
            });
        });
        finish_analysis(&console, cx).await;
        credentials.assert_reads(&[]);
        cx.dispatch_action(FindReferences);
        cx.run_until_parked();
        if let Some(task) = console.update(cx, |console, _| console.navigation.pending.take()) {
            task.await;
        }
        cx.run_until_parked();
        credentials.assert_reads(&[&source.credential_key()]);
        console.read_with(cx, |console, _| {
            assert!(!console.navigation.partial);
            assert_eq!(
                console.navigation.references.len(),
                if seeded { 2 } else { 1 }
            );
        });
        if seeded && cfg!(debug_assertions) {
            for _ in 0..3 {
                cx.update(|window, cx| {
                    window.draw(cx).clear(cx);
                    window.simulate_next_frame(cx);
                });
                cx.run_until_parked();
            }
            let hit = cx
                .debug_bounds("routine-reference")
                .expect("external routine result");
            cx.simulate_click(hit.center(), gpui::Modifiers::none());
            cx.run_until_parked();
            if let Some(task) = console.update(cx, |console, _| console.navigation.pending.take()) {
                task.await;
            }
            cx.run_until_parked();
            let definition = workspace
                .read_with(cx, |workspace, cx| workspace.active_item_as::<Console>(cx))
                .expect("definition");
            assert!(definition.read_with(cx, |item, _| item.operation
                == Operation::Routine("demo_caller".into())
                && item.page.is_none()));
            let editor = definition.read_with(cx, |console, _| console.editor.clone());
            editor.update(cx, |editor, cx| {
                assert!(editor.read_only(cx));
                let selection = editor
                    .selections
                    .newest::<MultiBufferOffset>(&editor.display_snapshot(cx));
                assert_eq!(
                    editor.text(cx).get(selection.start.0..selection.end.0),
                    Some(name)
                );
            });
        }
        panel.update(cx, |panel, cx| {
            panel.disconnect(source.id);
            cx.notify();
        });
        cx.run_until_parked();
        assert!(console.read_with(cx, |console, _| console.navigation.references.is_empty()));
    }
}
