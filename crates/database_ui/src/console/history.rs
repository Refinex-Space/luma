use super::*;
use db::kvp::KeyValueStore;
use serde::{Deserialize, Serialize};
use sqlparser::{
    dialect::{Dialect, MySqlDialect, PostgreSqlDialect, SQLiteDialect},
    tokenizer::{Token, Tokenizer, Whitespace},
};
use std::time::SystemTime;
use ui::{ContextMenu, PopoverMenu};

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
        let key = self.history_key();
        let panel = self.panel.clone();
        let source = self.source.clone();
        PopoverMenu::new("query-history")
            .trigger_with_tooltip(
                IconButton::new("history", IconName::Clock)
                    .aria_label(ui::t("Query history"))
                    .disabled(source.production),
                Tooltip::text(ui::t("Query history")),
            )
            .menu(move |window, cx| {
                let entries = read_history(&KeyValueStore::global(cx), source.id, &key)
                    .log_err()
                    .flatten()
                    .and_then(|json| serde_json::from_str::<Vec<Entry>>(&json).log_err())
                    .unwrap_or_default();
                Some(ContextMenu::build(window, cx, |mut menu, _, _| {
                    menu = menu.header(ui::t("Query history · literals omitted"));
                    if entries.is_empty() {
                        return menu.label(ui::t("No recent queries"));
                    }
                    for entry in entries {
                        let text = entry.statement;
                        let title = format!(
                            "{}  {}  ·  {} ms",
                            if entry.ok { "✓" } else { "×" },
                            text.chars().take(64).collect::<String>(),
                            entry.elapsed
                        );
                        let panel = panel.clone();
                        let source = source.clone();
                        menu = menu.entry(title, None, move |window, cx| {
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
                    let source = source.clone();
                    let panel = panel.clone();
                    menu.separator()
                        .entry(ui::t("Clear query history"), None, move |window, cx| {
                            let target = source.credential_key();
                            let id = source.id;
                            let prompt = window.prompt(
                                gpui::PromptLevel::Warning,
                                ui::t("Clear query history"),
                                Some(&crate::connection_target(&source)),
                                &[ui::t("Cancel"), ui::t("Clear")],
                                cx,
                            );
                            let store = KeyValueStore::global(cx);
                            let panel = panel.downgrade();
                            cx.spawn(async move |cx| {
                                if prompt.await == Ok(1)
                                    && clear(&store, id, &target, false).await.is_err()
                                {
                                    panel
                                        .update(cx, |panel, cx| {
                                            panel.error(ui::t("Cannot clear query history"));
                                            cx.notify();
                                        })
                                        .log_err();
                                }
                            })
                            .detach();
                        })
                }))
            })
            .anchor(gpui::Anchor::TopRight)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
