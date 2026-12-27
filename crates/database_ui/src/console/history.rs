use super::*;
use db::kvp::KeyValueStore;
use gpui::{DismissEvent, Subscription};
use serde::{Deserialize, Serialize};
use sqlparser::{
    dialect::{Dialect, MySqlDialect, PostgreSqlDialect, SQLiteDialect},
    tokenizer::{Token, Tokenizer, Whitespace},
};
use std::time::SystemTime;
use ui::{ListItem, PopoverMenu, ScrollableHandle as _, t};

static WRITER: std::sync::LazyLock<futures::lock::Mutex<()>> =
    std::sync::LazyLock::new(|| futures::lock::Mutex::new(()));

fn key_for(target: &str) -> String {
    format!("database.history.{target}")
}

fn history_scope(id: uuid::Uuid) -> String {
    format!("database.history.{id}")
}

fn read_history(
    store: &KeyValueStore,
    id: uuid::Uuid,
    key: &str,
) -> anyhow::Result<Option<String>> {
    match store.scoped(&history_scope(id)).read(key)? {
        Some(entries) => Ok(Some(entries)),
        None => store.read_kvp(key),
    }
}

pub(crate) async fn clear(
    store: &KeyValueStore,
    id: uuid::Uuid,
    target: &str,
    all_databases: bool,
) -> anyhow::Result<()> {
    let _guard = WRITER.lock().await;
    let namespace = history_scope(id);
    let history = store.scoped(&namespace);
    if all_databases {
        history.delete_all().await?;
    } else {
        history.delete(key_for(target)).await?;
    }
    store.delete_kvp(key_for(target)).await
}

#[derive(Serialize, Deserialize)]
struct Entry {
    statement: String,
    ok: bool,
    elapsed: u128,
    timestamp: u64,
}

fn template(engine: Engine, text: &str) -> Option<String> {
    if text.len() > MAX_CELL || text.contains("://") || text.contains("PRIVATE KEY") {
        return None;
    }
    let dialect: &dyn Dialect = match engine {
        Engine::Mysql | Engine::Mariadb => &MySqlDialect {},
        Engine::Postgres => &PostgreSqlDialect {},
        Engine::Sqlite => &SQLiteDialect {},
        Engine::Redis => {
            return text
                .split_whitespace()
                .next()
                .filter(|word| {
                    word.len() < 20 && word.bytes().all(|byte| byte.is_ascii_alphabetic())
                })
                .map(|word| word.to_ascii_uppercase());
        }
        Engine::Elasticsearch => {
            let mut words = text.lines().next()?.split_whitespace();
            let method = words.next()?.to_ascii_uppercase();
            let route = words.next()?.split('?').next()?;
            if words.next().is_some() {
                return None;
            }
            let parts = route.split('/').collect::<Vec<_>>();
            let pattern = match (method.as_str(), parts.as_slice()) {
                ("GET", ["", ""]) => "/",
                ("GET", ["", "_cluster", "health"]) => "/_cluster/health",
                ("GET" | "POST", ["", _, "_search"]) => "/{index}/_search",
                ("GET" | "PUT", ["", _, "_mapping"]) => "/{index}/_mapping",
                ("GET", ["", _, "_alias"]) => "/{index}/_alias",
                ("GET" | "PUT" | "DELETE", ["", _, "_doc", _]) => "/{index}/_doc/{id}",
                ("PUT", ["", _]) => "/{index}",
                _ => return None,
            };
            return Some(format!("{method} {pattern}"));
        }
    };
    let tokens = Tokenizer::new(dialect, text).tokenize().ok()?;
    let mut statement = String::new();
    for token in tokens {
        match token {
            Token::Word(ref word) if word.quote_style.is_none() => statement.push_str(&word.value),
            Token::Whitespace(Whitespace::Space | Whitespace::Tab | Whitespace::Newline) => {
                statement.push(' ')
            }
            Token::Whitespace(_) => return None,
            Token::Word(ref word)
                if word.quote_style == Some('"') && engine == Engine::Postgres
                    || word.quote_style == Some('`') =>
            {
                statement.push_str(&token.to_string())
            }
            Token::LParen
            | Token::RParen
            | Token::Comma
            | Token::Period
            | Token::SemiColon
            | Token::Plus
            | Token::Minus
            | Token::Mul
            | Token::Div
            | Token::Eq
            | Token::Lt
            | Token::Gt
            | Token::LtEq
            | Token::GtEq
            | Token::Neq => statement.push_str(&token.to_string()),
            _ => statement.push('?'),
        }
    }
    (!statement.trim().is_empty()).then_some(statement)
}

impl Console {
    fn history_key(&self) -> String {
        key_for(&self.source.credential_key())
    }

    pub(super) fn record_history(
        &mut self,
        op: &Operation,
        ok: bool,
        elapsed: u128,
        cx: &mut Context<Self>,
    ) {
        let Operation::Query(query) = op else { return };
        if self.source.production || !ok {
            return;
        }
        let Ok((session, _)) = self.panel.read(cx).query_session(&self.source) else {
            return;
        };
        let key = self.history_key();
        let engine = self.source.engine;
        let query = query.clone();
        let store = KeyValueStore::global(cx);
        cx.background_spawn(async move {
            let Some(statement) = template(engine, &query) else {
                return anyhow::Ok(());
            };
            let _guard = WRITER.lock().await;
            // A queued write must not recreate history after source removal.
            if !session.active() {
                return Ok(());
            }
            let id = session.source().id;
            let json = read_history(&store, id, &key)?.unwrap_or_else(|| "[]".into());
            let mut entries: Vec<Entry> = serde_json::from_str(&json)?;
            entries.retain(|entry| entry.statement != statement);
            entries.truncate(49);
            entries.insert(
                0,
                Entry {
                    statement,
                    ok,
                    elapsed,
                    timestamp: SystemTime::now()
                        .duration_since(SystemTime::UNIX_EPOCH)?
                        .as_secs(),
                },
            );
            store
                .scoped(&history_scope(id))
                .write(key, serde_json::to_string(&entries)?)
                .await
        })
        .detach_and_log_err(cx);
    }

    pub(super) fn history_button(&self, _cx: &Context<Self>) -> impl IntoElement {
        let panel = self.panel.clone();
        let source = self.source.clone();
        PopoverMenu::new("query-history")
            .trigger_with_tooltip(
                IconButton::new("history", IconName::Clock)
                    .aria_label(t("Query history"))
                    .disabled(source.production),
                Tooltip::text(if source.production {
                    t("History is disabled for production sources")
                } else {
                    t("Query history")
                }),
            )
            .menu(move |window, cx| {
                if source.production {
                    return None;
                }
                let mut others = panel
                    .read(cx)
                    .connections
                    .values()
                    .chain(
                        panel
                            .read(cx)
                            .query_targets
                            .values()
                            .map(|target| &target.connection),
                    )
                    .filter(|connection| connection.session.active())
                    .map(|connection| connection.session.source())
                    .filter(|other| {
                        !other.production && !other.lists_databases() && **other != source
                    })
                    .cloned()
                    .collect::<Vec<_>>();
                others.sort_by(|a, b| {
                    (&a.name, &a.database, a.id).cmp(&(&b.name, &b.database, b.id))
                });
                others.dedup();
                others.insert(0, source.clone());
                Some(cx.new(|cx| History::new(panel.clone(), others, window, cx)))
            })
            .anchor(gpui::Anchor::TopRight)
    }
}

const PERIODS: [u64; 4] = [0, 3_600, 86_400, 604_800];

fn now() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn age(seconds: u64) -> String {
    if seconds < 60 {
        t("Just now").to_owned()
    } else if seconds < 3600 {
        format!("{} {}", seconds / 60, t("min ago"))
    } else if seconds < 86400 {
        format!("{} {}", seconds / 3600, t("h ago"))
    } else {
        format!("{} {}", seconds / 86400, t("d ago"))
    }
}

fn matches(entries: &[Entry], text: &str, period: u64, time: u64) -> Vec<usize> {
    let term = text.trim().to_lowercase();
    entries
        .iter()
        .enumerate()
        .filter(|(_, entry)| {
            (period == 0 || time.saturating_sub(entry.timestamp) <= period)
                && (term.is_empty() || entry.statement.to_lowercase().contains(&term))
        })
        .map(|(index, _)| index)
        .collect()
}

struct History {
    panel: Entity<DatabasePanel>,
    sources: Vec<Source>,
    current: usize,
    entries: Vec<Entry>,
    matches: Vec<usize>,
    search: Entity<Editor>,
    selected: usize,
    period: u64,
    error: Option<&'static str>,
    scroll: gpui::UniformListScrollHandle,
    load: Option<Task<()>>,
    _subscription: Subscription,
}

impl History {
    fn new(
        panel: Entity<DatabasePanel>,
        sources: Vec<Source>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let search = cx.new(|cx| {
            let mut editor = Editor::single_line(window, cx);
            editor.set_show_edit_predictions(Some(false), window, cx);
            editor.set_placeholder_text(t("Filter query history"), window, cx);
            editor
        });
        let subscription = cx.subscribe(&search, |history: &mut Self, _, event, cx| {
            if matches!(event, editor::EditorEvent::BufferEdited) {
                history.filter(cx);
            }
        });
        let mut history = Self {
            panel,
            sources,
            current: 0,
            entries: Vec::new(),
            matches: Vec::new(),
            search,
            selected: 0,
            period: 0,
            error: None,
            scroll: Default::default(),
            load: None,
            _subscription: subscription,
        };
        history.select_source(0, cx);
        history
    }

    fn select_source(&mut self, index: usize, cx: &mut Context<Self>) {
        let Some(source) = self.sources.get(index) else {
            return;
        };
        self.current = index;
        self.entries.clear();
        self.matches.clear();
        self.error = None;
        let id = source.id;
        let key = key_for(&source.credential_key());
        let store = KeyValueStore::global(cx);
        let read = cx.background_spawn(async move {
            let Some(json) = read_history(&store, id, &key)? else {
                return anyhow::Ok(Vec::new());
            };
            let mut entries = serde_json::from_str::<Vec<Entry>>(&json)?;
            entries.retain(|entry| entry.statement.len() <= MAX_CELL);
            entries.sort_by_key(|entry| std::cmp::Reverse(entry.timestamp));
            entries.truncate(50);
            Ok(entries)
        });
        self.load = Some(cx.spawn(async move |history, cx| {
            let result = read.await;
            history
                .update(cx, |history, cx| {
                    if history.current != index {
                        return;
                    }
                    history.load = None;
                    match result {
                        Ok(entries) => history.entries = entries,
                        Err(_) => history.error = Some(t("Cannot read query history")),
                    }
                    history.filter(cx);
                })
                .log_err();
        }));
        cx.notify();
    }

    fn filter(&mut self, cx: &mut Context<Self>) {
        self.matches = matches(
            &self.entries,
            &self.search.read(cx).text(cx),
            self.period,
            now(),
        );
        self.selected = 0;
        self.scroll.set_offset(point(px(0.), px(0.)));
        cx.notify();
    }

    fn restore(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(entry) = self
            .matches
            .get(index)
            .and_then(|index| self.entries.get(*index))
        else {
            return;
        };
        let Some(source) = self.sources.get(self.current) else {
            return;
        };
        if source.production || self.panel.read(cx).query_session(source).is_err() {
            self.error = Some(t("Data source changed or disconnected"));
            cx.notify();
            return;
        }
        open(
            self.panel.clone(),
            source.clone(),
            Operation::Query(entry.statement.clone()),
            None,
            window,
            cx,
        );
        cx.emit(DismissEvent);
    }

    fn clear(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(source) = self.sources.get(self.current) else {
            return;
        };
        let target = source.credential_key();
        let id = source.id;
        let prompt = window.prompt(
            gpui::PromptLevel::Warning,
            t("Clear query history"),
            Some(&crate::connection_target(source)),
            &[t("Cancel"), t("Clear")],
            cx,
        );
        let store = KeyValueStore::global(cx);
        let panel = self.panel.downgrade();
        cx.spawn(async move |_, cx| {
            if prompt.await == Ok(1) && clear(&store, id, &target, false).await.is_err() {
                panel
                    .update(cx, |panel, cx| {
                        panel.error(t("Cannot clear query history"));
                        cx.notify();
                    })
                    .log_err();
            }
        })
        .detach();
        cx.emit(DismissEvent);
    }
}

impl Focusable for History {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.search.focus_handle(cx)
    }
}
impl EventEmitter<DismissEvent> for History {}

impl Render for History {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let count = self.matches.len();
        let list = gpui::uniform_list(
            "history-list",
            count,
            cx.processor(|history, range: Range<usize>, _, cx| {
                let time = now();
                range
                    .filter_map(|index| {
                        let entry = history.entries.get(*history.matches.get(index)?)?;
                        let details = format!(
                            "{} · {} ms",
                            age(time.saturating_sub(entry.timestamp)),
                            entry.elapsed
                        );
                        Some(
                            ListItem::new(("history-entry", index))
                                .height(rems(1.75))
                                .toggle_state(history.selected == index)
                                .child(
                                    Label::new(
                                        entry.statement.chars().take(256).collect::<String>(),
                                    )
                                    .single_line()
                                    .truncate()
                                    .buffer_font(cx),
                                )
                                .end_slot(
                                    Label::new(details)
                                        .size(LabelSize::Small)
                                        .color(Color::Muted),
                                )
                                .tooltip(Tooltip::text(t(
                                    "Restore in a new console without running",
                                )))
                                .on_click(cx.listener(move |history, _, window, cx| {
                                    history.restore(index, window, cx)
                                })),
                        )
                    })
                    .collect()
            }),
        )
        .track_scroll(&self.scroll)
        .h(rems(1.75 * count.min(8) as f32))
        .w_full();
        let source = self
            .sources
            .get(self.current)
            .map(|source| {
                if source.engine == Engine::Sqlite {
                    sqlite_target(&source.name, &source.database)
                } else if source.database.is_empty() {
                    source.name.clone()
                } else {
                    format!("{} / {}", source.name, source.database)
                }
            })
            .unwrap_or_default();
        let labels = [
            t("Any time"),
            t("Last hour"),
            t("Last 24 hours"),
            t("Last 7 days"),
        ];
        let mut periods = h_flex().gap_1().flex_wrap();
        for (index, (period, label)) in PERIODS.into_iter().zip(labels).enumerate() {
            periods = periods.child(
                Button::new(("history-period", index), label)
                    .label_size(LabelSize::Small)
                    .toggle_state(self.period == period)
                    .on_click(cx.listener(move |history, _, window, cx| {
                        history.period = period;
                        history.filter(cx);
                        history.search.focus_handle(cx).focus(window, cx);
                    })),
            );
        }
        v_flex()
            .w(rems(34.))
            .max_w(window.viewport_size().width - px(24.))
            .elevation_3(cx)
            .gap_1()
            .p_2()
            .on_mouse_down_out(cx.listener(|_, _, _, cx| cx.emit(DismissEvent)))
            .capture_key_down(cx.listener(|history, event: &KeyDownEvent, window, cx| {
                if event.keystroke.modifiers.modified()
                    || sql::composing(&history.search, window, cx)
                {
                    return;
                }
                match event.keystroke.key.as_str() {
                    "escape" => cx.emit(DismissEvent),
                    _ if !history.search.focus_handle(cx).contains_focused(window, cx) => return,
                    "enter" => history.restore(history.selected, window, cx),
                    "up" | "down" if !history.matches.is_empty() => {
                        history.selected = if event.keystroke.key == "up" {
                            history.selected.saturating_sub(1)
                        } else {
                            (history.selected + 1).min(history.matches.len() - 1)
                        };
                        history
                            .scroll
                            .scroll_to_item(history.selected, ScrollStrategy::Nearest);
                        cx.notify();
                    }
                    _ => return,
                }
                cx.stop_propagation();
            }))
            .child(
                h_flex()
                    .gap_1()
                    .child(Icon::new(IconName::Database).size(IconSize::Small))
                    .child(Label::new(source).single_line().truncate().flex_1())
                    .when(self.sources.len() > 1, |bar| {
                        bar.child(
                            tool(
                                "history-previous",
                                IconName::ChevronLeft,
                                t("Previous data source"),
                            )
                            .disabled(self.current == 0)
                            .on_click(cx.listener(
                                |history, _, _, cx| {
                                    history.select_source(history.current.saturating_sub(1), cx)
                                },
                            )),
                        )
                        .child(
                            tool(
                                "history-next",
                                IconName::ChevronRight,
                                t("Next data source"),
                            )
                            .disabled(self.current + 1 >= self.sources.len())
                            .on_click(cx.listener(
                                |history, _, _, cx| history.select_source(history.current + 1, cx),
                            )),
                        )
                    })
                    .child(
                        Label::new(t("Query history · literals omitted"))
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                    ),
            )
            .child(h_flex().child(crate::connection::input(&self.search, cx)))
            .child(periods)
            .when(self.load.is_some(), |view| view.child(SpinnerLabel::new()))
            .when_some(self.error, |view, error| {
                view.child(Label::new(error).color(Color::Error))
            })
            .when(
                count == 0 && self.load.is_none() && self.error.is_none(),
                |view| view.child(Label::new(t("No matching queries")).color(Color::Muted)),
            )
            .when(count > 0, |view| view.child(list))
            .child(
                h_flex()
                    .justify_between()
                    .child(
                        Label::new(format!("{count} / {}", self.entries.len()))
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                    )
                    .child(
                        Button::new("history-clear", t("Clear query history"))
                            .disabled(self.entries.is_empty())
                            .label_size(LabelSize::Small)
                            .on_click(
                                cx.listener(|history, _, window, cx| history.clear(window, cx)),
                            ),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[gpui::test]
    async fn restoring_a_history_template_opens_a_separate_idle_editor(
        cx: &mut gpui::TestAppContext,
    ) {
        let directory = tempfile::tempdir().expect("temporary database");
        let (console, cx) =
            execution::tests::sqlite_console(cx, &directory, database_core::Grant::None).await;
        let (panel, source, workspace) = console.read_with(cx, |view, cx| {
            (
                view.panel.clone(),
                view.source.clone(),
                view.panel.read(cx).workspace.upgrade().expect("workspace"),
            )
        });
        let statement = "UPDATE books SET title=? WHERE id=?";
        let json = serde_json::to_string(&[Entry {
            statement: statement.to_owned(),
            ok: true,
            timestamp: now(),
            elapsed: 20,
        }])
        .expect("history entry");
        let store = cx.read(KeyValueStore::global);
        store
            .scoped(&history_scope(source.id))
            .write(key_for(&source.credential_key()), json)
            .await
            .expect("seed history");
        let history =
            cx.update(|window, cx| cx.new(|cx| History::new(panel, vec![source], window, cx)));
        if let Some(task) = history.update(cx, |history, _| history.load.take()) {
            task.await;
        }
        history.update_in(cx, |history, window, cx| {
            assert_eq!(history.matches.len(), 1);
            history.restore(0, window, cx);
        });
        cx.run_until_parked();
        let restored = workspace
            .read_with(cx, |workspace, cx| workspace.active_item_as::<Console>(cx))
            .expect("restored editor");
        assert_ne!(restored.entity_id(), console.entity_id());
        restored.read_with(cx, |view, cx| {
            assert_eq!(view.editor.read(cx).text(cx), statement);
            assert!(view.running.is_none() && view.page.is_none());
        });
        assert_eq!(
            console.read_with(cx, |view, cx| view.editor.read(cx).text(cx)),
            "SELECT 1"
        );
        assert!(!cx.has_pending_prompt());
    }

    #[gpui::test]
    async fn clearing_history_is_scoped_to_the_connection(cx: &mut gpui::TestAppContext) {
        // The app database completes queued writes on its own SQLite worker.
        cx.executor().allow_parking();
        let store = cx.update(|cx| {
            cx.set_global(db::AppDatabase::test_new());
            KeyValueStore::global(cx)
        });
        for target in ["primary", "secondary"] {
            store
                .write_kvp(key_for(target), "[]".into())
                .await
                .expect("seed history");
        }
        let id = uuid::Uuid::new_v4();
        let namespace = history_scope(id);
        let history = store.scoped(&namespace);
        for target in ["primary", "sibling"] {
            history
                .write(key_for(target), "[]".into())
                .await
                .expect("scoped history");
        }
        clear(&store, id, "primary", false)
            .await
            .expect("clear history");
        assert_eq!(
            read_history(&store, id, &key_for("primary")).expect("read"),
            None
        );
        assert!(history.read(&key_for("sibling")).expect("read").is_some());
        clear(&store, id, "primary", true)
            .await
            .expect("remove source");
        assert!(history.read(&key_for("sibling")).expect("read").is_none());
        assert_eq!(store.read_kvp(&key_for("primary")).expect("read"), None);
        assert_eq!(
            store
                .read_kvp(&key_for("secondary"))
                .expect("read")
                .as_deref(),
            Some("[]")
        );
    }

    #[test]
    fn history_text_and_time_filters_compose() {
        let entries = [
            ("SELECT 数据", 20),
            ("SELECT 数据", 7200),
            ("UPDATE foo", 60),
        ]
        .into_iter()
        .map(|(statement, age)| Entry {
            statement: statement.into(),
            ok: true,
            elapsed: 0,
            timestamp: 10000 - age,
        })
        .collect::<Vec<_>>();
        assert_eq!(matches(&entries, "select 数", 3600, 10000), [0]);
        assert_eq!(matches(&entries, "数据", 0, 10000), [0, 1]);
        assert_eq!(matches(&entries, "", 3600, 10000), [0, 2]);
    }

    #[test]
    fn document_ids_and_inline_bodies_are_not_saved() {
        for request in [
            "POST /books/_search {\"query\":\"private_marker\"}",
            "GET /books/_doc/private_marker",
            "POST /books/_search\n{\"query\":\"private_marker\"}",
        ] {
            assert!(
                !template(Engine::Elasticsearch, request)
                    .is_some_and(|text| text.contains("private_marker"))
            );
        }
        assert!(
            !template(Engine::Sqlite, r#"SELECT "private_marker""#)
                .is_some_and(|text| text.contains("private_marker"))
        );
    }

    #[test]
    fn history_does_not_retain_literals_or_command_arguments() {
        for engine in [
            Engine::Sqlite,
            Engine::Postgres,
            Engine::Mysql,
            Engine::Mariadb,
        ] {
            let safe = template(
                engine,
                "SELECT title FROM books WHERE id=1234 AND author='hidden'",
            )
            .expect("template");
            assert!(safe.contains("books") && !safe.contains("1234") && !safe.contains("hidden"));
            assert!(template(engine, "SELECT 1 -- hidden").is_none());
        }
        assert_eq!(
            template(Engine::Redis, "SET key hidden").as_deref(),
            Some("SET")
        );
    }
}
