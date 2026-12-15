use super::*;
use gpui::{
    DismissEvent, KeyDownEvent, ScrollStrategy, Subscription, UniformListScrollHandle, uniform_list,
};
use std::{collections::HashSet, ops::Range, time::Duration};
use ui::{ListItem, SpinnerLabel};
use workspace::ModalView;

const MAX_RESULTS: usize = 4_000;
const MAX_RESULT_BYTES: usize = 2 * 1024 * 1024;
const REDIS_BATCHES: usize = 8;

pub(super) fn label(engine: Engine) -> &'static str {
    match engine {
        Engine::Mysql | Engine::Mariadb => t("Search all databases"),
        Engine::Redis => t("Search keys"),
        Engine::Elasticsearch => t("Search indices"),
        _ => t("Find database objects"),
    }
}

fn placeholder(engine: Engine, regex: bool) -> &'static str {
    match engine {
        Engine::Mysql | Engine::Mariadb => t("Object name or database.object"),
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

struct Search {
    panel: Entity<DatabasePanel>,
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
    _subscriptions: [Subscription; 2],
}

pub(super) fn open(
    panel: Entity<DatabasePanel>,
    source: &Source,
    window: &mut Window,
    cx: &mut App,
) {
    let state = panel.read(cx);
    let Ok((session, credential)) = state.session(source) else {
        return;
    };
    let workspace = state.workspace.clone();
    window.defer(cx, move |window, cx| {
        if !session.active() {
            return;
        }
        workspace
            .update(cx, |workspace, cx| {
                workspace.toggle_modal(window, cx, |window, cx| {
                    let input = cx.new(|cx| {
                        let mut input = Editor::single_line(window, cx);
                        input.set_show_edit_predictions(Some(false), window, cx);
                        input.set_placeholder_text(
                            placeholder(session.source().engine, false),
                            window,
                            cx,
                        );
                        input
                    });
                    let changed = cx.subscribe_in(
                        &input,
                        window,
                        |this: &mut Search, _, event, window, cx| {
                            if matches!(event, EditorEvent::BufferEdited) {
                                this.restart(window, cx);
                            }
                        },
                    );
                    let observed = cx.observe(&panel, |this: &mut Search, _, cx| {
                        if !this.session.active() {
                            this.task = None;
                            this.hits.clear();
                            cx.emit(DismissEvent);
                        }
                    });
                    let mut search = Search {
                        panel,
                        session,
                        credential,
                        input,
                        regex: false,
                        query: String::new(),
                        hits: vec![],
                        keys: HashSet::new(),
                        bytes: 0,
                        selected: 0,
                        next: None,
                        truncated: false,
                        task: None,
                        error: None,
                        scroll: UniformListScrollHandle::new(),
                        _subscriptions: [changed, observed],
                    };
                    search.restart(window, cx);
                    search
                });
            })
            .log_err();
    });
}

impl Search {
    fn restart(&mut self, window: &mut Window, cx: &mut Context<Self>) {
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
        self.task = None;
        cx.emit(DismissEvent);
        console::open_search_hit(
            self.panel.clone(),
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
            "escape" => cx.emit(DismissEvent),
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

impl ModalView for Search {
    fn fade_out_background(&self) -> bool {
        true
    }
}
impl EventEmitter<DismissEvent> for Search {}
impl Focusable for Search {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.input.focus_handle(cx)
    }
}

impl Render for Search {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let source = self.session.source();
        let engine = source.engine;
        let busy = self.task.is_some();
        let count = self.hits.len();
        let scroll = uniform_list(
            "object-results",
            count,
            cx.processor(|this, range: Range<usize>, window, cx| {
                range
                    .filter_map(|index| {
                        let hit = this.hits.get(index)?;
                        let selected = index == this.selected;
                        let title = match &hit.database {
                            Some(database) => format!("{database} · {}", hit.name),
                            None => hit.name.clone(),
                        };
                        let narrow = window.viewport_size().width < px(545.);
                        Some(
                            ListItem::new(("search-hit", index))
                                .height(rems(2.))
                                .toggle_state(selected)
                                .aria_label(SharedString::from(format!("{title} · {}", hit.detail)))
                                .start_slot(
                                    Icon::new(hit.icon(this.session.source().engine))
                                        .size(IconSize::Small)
                                        .color(if selected {
                                            Color::Accent
                                        } else {
                                            Color::Muted
                                        }),
                                )
                                .child(Label::new(hit.name.clone()).single_line().truncate_middle())
                                .end_slot(
                                    h_flex()
                                        .gap_2()
                                        .when_some(
                                            hit.database.clone().filter(|_| hit.kind != "DATABASE"),
                                            |row, database| {
                                                row.child(
                                                    h_flex()
                                                        .gap_1()
                                                        .max_w(if narrow {
                                                            rems(7.)
                                                        } else {
                                                            rems(12.)
                                                        })
                                                        .overflow_hidden()
                                                        .child(
                                                            Icon::new(IconName::Database)
                                                                .size(IconSize::XSmall)
                                                                .color(Color::Muted),
                                                        )
                                                        .child(
                                                            Label::new(database)
                                                                .truncate_middle()
                                                                .color(if selected {
                                                                    Color::Accent
                                                                } else {
                                                                    Color::Default
                                                                })
                                                                .size(LabelSize::Small),
                                                        ),
                                                )
                                            },
                                        )
                                        .child(
                                            h_flex()
                                                .justify_end()
                                                .when(
                                                    this.session.source().engine.is_sql()
                                                        && !narrow,
                                                    |cell| cell.w(rems(5.)),
                                                )
                                                .child(
                                                    Label::new(hit.detail.clone())
                                                        .size(LabelSize::Small)
                                                        .color(if selected {
                                                            Color::Default
                                                        } else {
                                                            Color::Muted
                                                        }),
                                                ),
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
        .h((window.viewport_size().height * 0.45)
            .min(rems(2. * count.min(12) as f32).to_pixels(window.rem_size())));
        v_flex()
            .elevation_2(cx)
            .w((window.viewport_size().width - px(48.)).clamp(px(285.), px(570.)))
            .gap_2()
            .p_2()
            .capture_key_down(cx.listener(Self::key))
            .child(
                h_flex()
                    .px_1()
                    .gap_2()
                    .child(connection::engine_icon(engine, cx))
                    .child(Label::new(label(engine)).weight(gpui::FontWeight::MEDIUM))
                    .child(
                        Label::new(source.name.clone())
                            .truncate()
                            .single_line()
                            .color(Color::Muted)
                            .size(LabelSize::Small),
                    )
                    .child(div().flex_1())
                    .child(
                        IconButton::new("close-search", IconName::Close)
                            .aria_label(t("Close"))
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(DismissEvent))),
                    ),
            )
            .child(
                h_flex()
                    .gap_1()
                    .child(connection::input(&self.input, cx))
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
                    }),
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
pub(super) async fn test_search(
    panel: &Entity<DatabasePanel>,
    source: &Source,
    cx: &mut gpui::VisualTestContext,
) {
    let workspace = panel
        .read_with(cx, |panel, _| panel.workspace.upgrade())
        .expect("workspace");
    panel.update_in(cx, |panel, window, cx| {
        panel.search = Some(cx.new(|cx| {
            let mut editor = Editor::single_line(window, cx);
            editor.set_text("previous-source-filter", window, cx);
            editor
        }));
    });
    cx.update(|window, cx| open(panel.clone(), source, window, cx));
    cx.run_until_parked();
    let view = workspace
        .read_with(cx, |workspace, cx| workspace.active_modal::<Search>(cx))
        .expect("search");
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
    cx.update(|window, cx| open(panel.clone(), source, window, cx));
    cx.run_until_parked();
    let view = workspace
        .read_with(cx, |workspace, cx| workspace.active_modal::<Search>(cx))
        .expect("key finder");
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
mod visual;
