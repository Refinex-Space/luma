use super::*;
use gpui::{KeyDownEvent, ScrollStrategy, Subscription, UniformListScrollHandle, uniform_list};
use std::{collections::HashSet, ops::Range, time::Duration};
use ui::{ListItem, SpinnerLabel};

const MAX_RESULTS: usize = 4_000;
const MAX_RESULT_BYTES: usize = 2 * 1024 * 1024;
const REDIS_BATCHES: usize = 8;

fn placeholder(engine: Engine, regex: bool) -> &'static str {
    match engine {
        Engine::Mysql | Engine::Mariadb => t("Search databases, tables, views and routines"),
        Engine::Redis if regex => t("Regular expression, e.g. ^user:[0-9]+$"),
        Engine::Redis => t("Key name or pattern, e.g. user:*"),
        Engine::Elasticsearch => t("Index name"),
        _ => t("Object name"),
    }
}

struct Hit {
    name: String,
    kind: String,
    database: Option<String>,
    detail: String,
}

impl Hit {
    fn parse(engine: Engine, row: Vec<Option<String>>) -> Option<Self> {
        let mut values = row.into_iter();
        let name = values.next()??;
        let kind = values.next()??;
        if name.is_empty() || name.contains(char::is_control) || kind.contains(char::is_control) {
            return None;
        }
        let extra = values.next().flatten();
        let mut database = None;
        let detail = match engine {
            Engine::Redis => match extra.as_deref() {
                None | Some("-1") => kind.clone(),
                Some(ttl) => format!("{kind} · {ttl}s"),
            },
            Engine::Elasticsearch => extra.unwrap_or_default(),
            _ => {
                if matches!(engine, Engine::Mysql | Engine::Mariadb) {
                    let target =
                        extra.filter(|db| !db.is_empty() && !db.contains(char::is_control))?;
                    database = Some(target);
                }
                match kind.as_str() {
                    "DATABASE" if database.as_ref() == Some(&name) => t("Database"),
                    "TABLE" => t("Table"),
                    "VIEW" => t("View"),
                    "PROCEDURE" => t("Procedure"),
                    "FUNCTION" => t("Function"),
                    _ => return None,
                }
                .to_owned()
            }
        };
        Some(Self {
            name,
            kind,
            database,
            detail,
        })
    }

    fn icon(&self, engine: Engine) -> IconName {
        match engine {
            Engine::Redis => match self.kind.as_str() {
                "string" => IconName::Quote,
                "list" => IconName::ListTree,
                "stream" => IconName::BoltOutlined,
                "set" | "zset" => IconName::Table,
                _ => IconName::Hash,
            },
            Engine::Elasticsearch => IconName::ListTree,
            _ => match self.kind.as_str() {
                "DATABASE" => IconName::Database,
                "VIEW" => IconName::Eye,
                "PROCEDURE" => IconName::Code,
                "FUNCTION" => IconName::BoltOutlined,
                _ => IconName::Table,
            },
        }
    }

    fn target(&self, session: &Session) -> Result<Source> {
        if let Some(database) = &self.database {
            return Ok(session.select_database(database.clone())?.source().clone());
        }
        Ok(session.source().clone())
    }
}

pub(super) struct Search {
    panel: WeakEntity<DatabasePanel>,
    session: Session,
    credential: bool,
    input: Entity<Editor>,
    regex: bool,
    query: String,
    hits: Vec<Hit>,
    keys: HashSet<String>,
    bytes: usize,
    selected: usize,
    next: Option<u64>,
    truncated: bool,
    task: Option<Task<()>>,
    error: Option<String>,
    scroll: UniformListScrollHandle,
    _subscription: Subscription,
}

impl DatabasePanel {
    pub(super) fn sync_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((session, credential)) = self
            .selected
            .and_then(|id| self.connections.get(&id))
            .and_then(|connection| self.tree_session(connection.session.source()).ok())
        else {
            self.search = None;
            return;
        };
        if self
            .search
            .as_ref()
            .is_some_and(|search| search.read(cx).session.id == session.id)
        {
            return;
        }
        let panel = cx.weak_entity();
        let input = cx.new(|cx| {
            let mut input = Editor::single_line(window, cx);
            input.set_show_edit_predictions(Some(false), window, cx);
            input.set_placeholder_text(placeholder(session.source().engine, false), window, cx);
            input
        });
        let search = cx.new(|cx| {
            let subscription =
                cx.subscribe_in(&input, window, |this: &mut Search, _, event, window, cx| {
                    if matches!(event, EditorEvent::BufferEdited) {
                        this.restart(window, cx);
                    }
                });
            Search {
                panel,
                session,
                credential,
                input,
                regex: false,
                query: String::new(),
                hits: Vec::new(),
                keys: HashSet::new(),
                bytes: 0,
                selected: 0,
                next: None,
                truncated: false,
                task: None,
                error: None,
                scroll: UniformListScrollHandle::new(),
                _subscription: subscription,
            }
        });
        cx.observe(&search, |_, _, cx| cx.notify()).detach();
        self.search = Some(search);
    }
}

impl Search {
    pub(super) fn filtering(&self) -> bool {
        !self.query.is_empty() || self.error.is_some()
    }

    fn clear(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.input
            .update(cx, |editor, cx| editor.set_text("", window, cx));
        self.restart(window, cx);
    }

    pub(super) fn restart(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.task = None;
        self.error = None;
        self.hits.clear();
        self.keys.clear();
        self.bytes = 0;
        self.truncated = false;
        self.next = None;
        self.selected = 0;
        self.scroll = UniformListScrollHandle::new();
        let input = self.input.read(cx);
        if input.buffer().read(cx).len(cx).0 > 256 {
            self.query.clear();
            self.error = Some(t("Enter a search pattern up to 256 bytes").into());
        } else {
            self.query = input.text(cx);
            if !self.query.is_empty() {
                self.next = Some(0);
                self.fetch(true, window, cx);
            }
        }
        cx.notify();
    }

    fn fetch(&mut self, wait: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.task.is_some() || !self.session.active() {
            return;
        }
        let Some(mut cursor) = self.next else {
            return;
        };
        let session = self.session.clone();
        let credential = self.credential;
        let filter = self.query.clone();
        let regex = self.regex;
        let batches = if session.source().engine == Engine::Redis {
            REDIS_BATCHES
        } else {
            1
        };
        self.error = None;
        let delay = cx.background_executor().timer(Duration::from_millis(200));
        self.task = Some(cx.spawn_in(window, async move |this, cx| {
            if wait {
                delay.await;
            }
            for _ in 0..batches {
                if !session.active() {
                    return;
                }
                let operation = Operation::Search {
                    filter: filter.clone(),
                    cursor,
                    regex,
                };
                let Ok(job) = cx.update(|window, cx| {
                    DatabasePanel::execute(
                        session.clone(),
                        credential,
                        None,
                        operation,
                        Actor::User,
                        false,
                        window,
                        cx,
                    )
                }) else {
                    return;
                };
                let result = job.await;
                let Ok(Some(next)) = this.update(cx, |this, cx| {
                    if !session.active()
                        || this.query != filter
                        || this.regex != regex
                        || this.next != Some(cursor)
                    {
                        return None;
                    }
                    match result {
                        Ok(page) => this.merge(page),
                        Err(error) => this.error = Some(t(&error.to_string()).to_owned()),
                    }
                    cx.notify();
                    if this.error.is_some() || this.hits.len() >= database_core::MAX_ROWS {
                        None
                    } else {
                        this.next
                    }
                }) else {
                    break;
                };
                cursor = next;
            }
            this.update(cx, |this, cx| {
                if this.query == filter && this.regex == regex {
                    this.task = None;
                    cx.notify();
                }
            })
            .log_err();
        }));
        cx.notify();
    }

    fn merge(&mut self, page: Page) {
        self.next = page.next;
        self.truncated |= page.truncated;
        let engine = self.session.source().engine;
        if page.truncated && engine.is_sql() {
            self.next = None;
            return;
        }
        for row in page.rows {
            let Some(hit) = Hit::parse(engine, row) else {
                self.truncated = true;
                continue;
            };
            if engine == Engine::Redis && self.keys.contains(&hit.name) {
                continue;
            }
            let bytes = hit.name.len()
                + hit.kind.len()
                + hit.detail.len()
                + hit.database.as_ref().map_or(0, String::len);
            if self.hits.len() >= MAX_RESULTS || self.bytes + bytes > MAX_RESULT_BYTES {
                self.next = None;
                self.truncated = true;
                break;
            }
            if engine == Engine::Redis {
                self.keys.insert(hit.name.clone());
            }
            self.bytes += bytes;
            self.hits.push(hit);
        }
    }

    fn activate(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(hit) = self.hits.get(index) else {
            return;
        };
        if !self.session.active() || self.input.read(cx).text(cx) != self.query {
            return;
        }
        let source = match hit.target(&self.session) {
            Ok(source) => source,
            Err(error) => {
                self.error = Some(t(&error.to_string()).to_owned());
                cx.notify();
                return;
            }
        };
        let (operation, kind) = match hit.kind.as_str() {
            "DATABASE" if source.engine.is_sql() => (Operation::Query(String::new()), None),
            "FUNCTION" | "PROCEDURE" if source.engine.is_sql() => {
                (Operation::Routine(hit.name.clone()), Some(hit.kind.clone()))
            }
            _ => (
                Operation::Browse {
                    object: hit.name.clone(),
                    offset: 0,
                },
                None,
            ),
        };
        let Some(panel) = self.panel.upgrade() else {
            return;
        };
        self.clear(window, cx);
        if source.engine == Engine::Elasticsearch
            && let Operation::Browse { object, .. } = &operation
        {
            elastic_view::open(panel, source, object.clone(), window, cx);
            return;
        }
        if matches!(operation, Operation::Query(_)) && source.engine.is_sql() {
            panel.update(cx, |panel, cx| panel.reveal_database(source, window, cx));
            return;
        }
        console::open_search_hit(
            panel,
            self.session.clone(),
            source,
            operation,
            kind,
            window,
            cx,
        );
    }

    fn key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        match event.keystroke.key.as_str() {
            "escape" => self.clear(window, cx),
            "up" | "down" if !self.hits.is_empty() => {
                self.selected = if event.keystroke.key == "up" {
                    self.selected.saturating_sub(1)
                } else {
                    (self.selected + 1).min(self.hits.len() - 1)
                };
                self.scroll
                    .scroll_to_item(self.selected, ScrollStrategy::Nearest);
                cx.notify();
            }
            "enter" if !self.hits.is_empty() => self.activate(self.selected, window, cx),
            "enter" if self.next.is_some() => self.fetch(false, window, cx),
            _ => return,
        }
        cx.stop_propagation();
    }
}

impl Render for Search {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let engine = self.session.source().engine;
        let count = self.hits.len();
        let busy = self.task.is_some();
        let scroll = uniform_list(
            "object-results",
            count,
            cx.processor(|this, range: Range<usize>, _, cx| {
                range
                    .filter_map(|index| {
                        let hit = this.hits.get(index)?;
                        let selected = this.selected == index;
                        let title = match &hit.database {
                            Some(database) => format!("{database} · {} · {}", hit.name, hit.detail),
                            None => format!("{} · {}", hit.name, hit.detail),
                        };
                        let database = hit.database.as_ref().filter(|_| hit.kind != "DATABASE");
                        Some(
                            ListItem::new(("search-hit", index))
                                .height(if hit.database.is_some() {
                                    rems(2.95)
                                } else {
                                    rems(2.)
                                })
                                .toggle_state(selected)
                                .aria_label(SharedString::from(title.clone()))
                                .start_slot(
                                    Icon::new(hit.icon(this.session.source().engine))
                                        .size(IconSize::Small)
                                        .color(if selected {
                                            Color::Accent
                                        } else {
                                            Color::Muted
                                        }),
                                )
                                .child(
                                    v_flex()
                                        .min_w_0()
                                        .flex_1()
                                        .child(
                                            Label::new(hit.name.clone())
                                                .single_line()
                                                .truncate_middle(),
                                        )
                                        .when_some(database, |cell, name| {
                                            cell.child(
                                                Label::new(name.clone())
                                                    .size(LabelSize::XSmall)
                                                    .color(if selected {
                                                        Color::Accent
                                                    } else {
                                                        Color::Muted
                                                    })
                                                    .single_line()
                                                    .truncate_middle(),
                                            )
                                        }),
                                )
                                .end_slot(
                                    Label::new(hit.detail.clone()).size(LabelSize::Small).color(
                                        if selected {
                                            Color::Default
                                        } else {
                                            Color::Muted
                                        },
                                    ),
                                )
                                .tooltip(Tooltip::text(title))
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.activate(index, window, cx)
                                })),
                        )
                    })
                    .collect()
            }),
        )
        .track_scroll(&self.scroll)
        .w_full()
        .min_h_0()
        .flex_1();
        let filtering = self.filtering();
        v_flex()
            .w_full()
            .gap_1()
            .when_else(
                filtering,
                |this| this.flex_1().min_h(rems(7.)),
                |this| this.flex_none(),
            )
            .capture_key_down(cx.listener(Self::key))
            .child(
                h_flex().w_full().flex_none().px_1().gap_1().child(
                    h_flex()
                        .flex_1()
                        .min_w_0()
                        .px_1p5()
                        .py_1()
                        .gap_1()
                        .rounded_md()
                        .border_1()
                        .border_color(cx.theme().colors().border)
                        .bg(cx.theme().colors().editor_background)
                        .child(
                            Icon::new(IconName::MagnifyingGlass)
                                .size(IconSize::Small)
                                .color(Color::Muted),
                        )
                        .child(div().flex_1().min_w_0().child(self.input.clone()))
                        .when(engine == Engine::Redis, |row| {
                            row.child(
                                IconButton::new("key-regex", IconName::Regex)
                                    .toggle_state(self.regex)
                                    .aria_label(t("Regular expression"))
                                    .tooltip(Tooltip::text(t("Regular expression")))
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.regex = !this.regex;
                                        this.input.update(cx, |editor, cx| {
                                            editor.set_placeholder_text(
                                                placeholder(Engine::Redis, this.regex),
                                                window,
                                                cx,
                                            )
                                        });
                                        this.input.focus_handle(cx).focus(window, cx);
                                        this.restart(window, cx);
                                    })),
                            )
                        })
                        .when(filtering, |row| {
                            row.child(
                                IconButton::new("clear-search", IconName::Close)
                                    .icon_size(IconSize::Small)
                                    .aria_label(t("Clear search"))
                                    .tooltip(Tooltip::text(t("Clear search")))
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.clear(window, cx);
                                        this.input.focus_handle(cx).focus(window, cx);
                                    })),
                            )
                        }),
                ),
            )
            .when(count > 0, |view| view.child(scroll))
            .when_some(self.error.clone(), |view, error| {
                view.child(Label::new(error).color(Color::Error).size(LabelSize::Small))
            })
            .when(self.truncated, |view| {
                view.child(
                    Label::new(t("Object list truncated"))
                        .color(Color::Warning)
                        .size(LabelSize::Small),
                )
            })
            .when(!self.query.is_empty() && self.error.is_none(), |view| {
                view.child(
                    h_flex()
                        .px_1()
                        .gap_1()
                        .when(busy, |row| row.child(SpinnerLabel::new()))
                        .child(
                            Label::new(
                                if count == 0
                                    && !busy
                                    && self.error.is_none()
                                    && self.next.is_none()
                                    && !self.truncated
                                {
                                    t("No matching objects").to_owned()
                                } else {
                                    format!("{} · {count}", t("Results"))
                                },
                            )
                            .color(Color::Muted)
                            .size(LabelSize::Small),
                        )
                        .child(div().flex_1())
                        .when(busy, |row| {
                            row.child(Button::new("cancel-search", t("Stop")).on_click(
                                cx.listener(|this, _, _, cx| {
                                    this.task = None;
                                    cx.notify();
                                }),
                            ))
                        })
                        .when(
                            !busy && self.next.is_some() && self.error.is_none(),
                            |row| {
                                row.child(
                                    Button::new("continue-search", t("Continue search")).on_click(
                                        cx.listener(|this, _, window, cx| {
                                            this.fetch(false, window, cx)
                                        }),
                                    ),
                                )
                            },
                        ),
                )
            })
    }
}

#[cfg(test)]
fn inline_search(
    panel: &Entity<DatabasePanel>,
    source: &Source,
    cx: &mut gpui::VisualTestContext,
) -> Entity<Search> {
    let view = panel.update_in(cx, |panel, window, cx| {
        panel.selected = Some(source.id);
        panel.sync_search(window, cx);
        panel.search.clone().expect("inline search")
    });
    cx.run_until_parked();
    view
}

#[cfg(test)]
pub(super) async fn test_search(
    panel: &Entity<DatabasePanel>,
    source: &Source,
    cx: &mut gpui::VisualTestContext,
) {
    let workspace = panel
        .read_with(cx, |panel, _| panel.workspace.upgrade())
        .expect("workspace");
    let view = inline_search(panel, source, cx);
    let input = view.read_with(cx, |view, cx| {
        assert!(view.input.read(cx).text(cx).is_empty());
        assert!(view.task.is_none());
        view.input.clone()
    });
    for pattern in ["irrelevant", "target_probe"] {
        input.update_in(cx, |input, window, cx| input.set_text(pattern, window, cx));
        cx.run_until_parked();
    }
    cx.executor().advance_clock(Duration::from_millis(220));
    cx.run_until_parked();
    if let Some(task) = view.update(cx, |view, _| view.task.take()) {
        task.await;
    }
    cx.run_until_parked();
    view.update_in(cx, |view, window, cx| {
        assert_eq!(view.query, "target_probe");
        assert!(view.error.is_none(), "{:?}", view.error);
        let targets = view
            .hits
            .iter()
            .map(|hit| hit.database.as_deref())
            .collect::<Vec<_>>();
        assert_eq!(targets, [Some("luma"), Some("luma_secondary")]);
        view.activate(1, window, cx);
    });
    cx.run_until_parked();
    assert!(workspace.read_with(cx, |workspace, cx| {
        workspace
            .active_item(cx)
            .is_some_and(|item| item.tab_content_text(0, cx).contains("luma_secondary"))
    }));
    assert!(panel.read_with(cx, |panel, _| panel.session(source).is_ok()));
}

#[cfg(test)]
pub(super) async fn test_key_search(
    panel: &Entity<DatabasePanel>,
    source: &Source,
    key: &str,
    cx: &mut gpui::VisualTestContext,
) {
    let workspace = panel
        .read_with(cx, |panel, _| panel.workspace.upgrade())
        .expect("workspace");
    let view = inline_search(panel, source, cx);
    for (regex, pattern, invalid) in [
        (false, format!("{key}*"), false),
        (true, "[invalid".to_owned(), true),
        (true, format!("^{key}$"), false),
    ] {
        let input = view.update(cx, |view, _| {
            view.regex = regex;
            view.input.clone()
        });
        input.update_in(cx, |editor, window, cx| {
            editor.set_text(pattern, window, cx)
        });
        cx.run_until_parked();
        cx.executor().advance_clock(Duration::from_millis(220));
        cx.run_until_parked();
        if let Some(task) = view.update(cx, |view, _| view.task.take()) {
            task.await;
        }
        cx.run_until_parked();
        view.update(cx, |view, _| {
            if invalid {
                assert!(view.error.is_some() && view.hits.is_empty());
            } else {
                assert!(view.error.is_none(), "{:?}", view.error);
                assert_eq!(view.hits.len(), 1);
                assert_eq!(view.hits.first().map(|hit| hit.name.as_str()), Some(key));
                let mut duplicate = Page::new(&["Key", "Type", "TTL (s)"]);
                duplicate.push(vec![
                    Some(key.to_owned()),
                    Some("string".to_owned()),
                    Some("-1".to_owned()),
                ]);
                view.merge(duplicate);
                assert_eq!(view.hits.len(), 1);
            }
        });
    }
    view.update_in(cx, |view, window, cx| view.activate(0, window, cx));
    cx.run_until_parked();
    assert!(workspace.read_with(cx, |workspace, cx| {
        workspace
            .active_item(cx)
            .is_some_and(|item| item.tab_content_text(0, cx).contains(key))
    }));
}

#[cfg(all(test, target_os = "macos"))]
pub(crate) mod visual;
