use super::*;
use database_core::{FilterOperator, TableFilter, TableView};
use futures::future::{Either, select};

const MAX_FIELDS: usize = 8;
const PAGE_SIZE: usize = 25;
const TIME_LIMIT: Duration = Duration::from_secs(15);

#[derive(Clone, Debug, PartialEq, Eq)]
struct Field {
    table: String,
    column: String,
}

impl Field {
    fn operation(&self) -> Operation {
        Operation::Browse {
            object: self.table.clone(),
            offset: 0,
        }
    }

    fn view(&self, value: &str) -> TableView {
        TableView {
            filters: vec![TableFilter {
                column: self.column.clone(),
                operator: FilterOperator::Contains,
                value: value.to_owned(),
            }],
            page_size: PAGE_SIZE,
            ..Default::default()
        }
    }
}

#[derive(Default)]
struct Budget {
    rows: usize,
    bytes: usize,
}

impl Budget {
    fn can_request(&self) -> bool {
        // Reserve a whole bounded driver page before sending the next query.
        self.rows + PAGE_SIZE <= database_core::MAX_ROWS
            && self.bytes + database_core::MAX_BYTES <= MAX_RESULT_BYTES
    }

    fn account(&mut self, page: &Page) {
        self.rows += page.rows.len();
        self.bytes += page
            .rows
            .iter()
            .flatten()
            .map(|value| size_of::<Option<String>>() + value.as_ref().map_or(0, String::len))
            .sum::<usize>();
    }
}

pub(super) struct Contents {
    id: gpui::EntityId,
    search: WeakEntity<Search>,
    source: Source,
    binding: std::sync::Arc<Uuid>,
    pub(super) input: Entity<Editor>,
    tables: Vec<String>,
    table: Option<String>,
    columns: Vec<String>,
    fields: Vec<Field>,
    lookup: Option<Task<()>>,
    running: Option<Task<()>>,
    request: Uuid,
    results: Vec<(Field, Result<Page, String>)>,
    selected: Option<usize>,
    scroll: gpui::ScrollHandle,
    status: Option<(String, Color)>,
    _subscription: Subscription,
}

impl Contents {
    pub(super) fn new(
        search: WeakEntity<Search>,
        source: Source,
        binding: std::sync::Arc<Uuid>,
        tables: Vec<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let input = cx.new(|cx| {
            let mut input = Editor::single_line(window, cx);
            input.set_show_edit_predictions(Some(false), window, cx);
            input.set_placeholder_text(t("Value contains…"), window, cx);
            input
        });
        let subscription = cx.subscribe(&input, |view: &mut Self, _, event, cx| {
            if matches!(event, EditorEvent::BufferEdited) {
                view.invalidate(cx);
            }
        });
        Self {
            id: cx.entity_id(),
            search,
            source,
            binding,
            input,
            tables,
            table: None,
            columns: Vec::new(),
            fields: Vec::new(),
            lookup: None,
            running: None,
            request: Uuid::new_v4(),
            results: Vec::new(),
            selected: None,
            scroll: gpui::ScrollHandle::new(),
            status: None,
            _subscription: subscription,
        }
    }

    fn invalidate(&mut self, cx: &mut Context<Self>) {
        self.running = None;
        self.request = Uuid::new_v4();
        self.results.clear();
        self.selected = None;
        self.status = None;
        cx.notify();
    }

    fn panel(&self, cx: &App) -> Option<Entity<DatabasePanel>> {
        let search = self.search.upgrade()?;
        let search = search.read(cx);
        if !search.current(search.request, cx)
            || !search
                .contents
                .as_ref()
                .is_some_and(|contents| contents.entity_id() == self.id)
        {
            return None;
        }
        let panel = search.panel.upgrade()?;
        let (session, _) = panel.read(cx).query_session(&self.source).ok()?;
        (session.id == *self.binding).then_some(panel)
    }

    fn load_table(&mut self, table: String, window: &mut Window, cx: &mut Context<Self>) {
        let Some(panel) = self.panel(cx) else { return };
        self.columns.clear();
        self.table = Some(table.clone());
        self.status = None;
        let lookup = DatabasePanel::columns(panel, self.source.clone(), table.clone(), window, cx);
        self.lookup = Some(cx.spawn(async move |view, cx| {
            let result = lookup.await;
            view.update(cx, |view, cx| {
                if view.table.as_ref() != Some(&table) || view.panel(cx).is_none() {
                    return;
                }
                view.lookup = None;
                match result {
                    Ok(columns) if !columns.is_empty() => {
                        view.columns = columns.into_iter().map(|(column, _)| column).collect()
                    }
                    Ok(_) => {
                        view.status = Some((t("Table metadata is incomplete").into(), Color::Error))
                    }
                    Err(error) => view.status = Some((t(&error.to_string()).into(), Color::Error)),
                }
                cx.notify();
            })
            .log_err();
        }));
        cx.notify();
    }

    fn toggle(&mut self, field: Field, cx: &mut Context<Self>) {
        if self.running.is_some() {
            return;
        }
        self.invalidate(cx);
        if self.fields.contains(&field) {
            self.fields.retain(|current| current != &field);
        } else if self.fields.len() < MAX_FIELDS {
            self.fields.push(field);
        } else {
            self.status = Some((t("Select up to 8 columns").into(), Color::Warning));
        }
    }

    fn cancel(&mut self, cx: &mut Context<Self>) {
        self.request = Uuid::new_v4();
        self.running = None;
        self.status = Some((t("Stopped · Partial results").into(), Color::Warning));
        cx.notify();
    }

    fn start(&mut self, cx: &mut Context<Self>) {
        if self.running.is_some() || self.fields.is_empty() {
            return;
        }
        let value = self.input.read(cx).text(cx);
        if value.is_empty() || value.len() > 256 || value.contains(char::is_control) {
            self.status = Some((
                t("Enter a search pattern up to 256 bytes").into(),
                Color::Error,
            ));
            cx.notify();
            return;
        }
        let Some((session, credential)) = self
            .panel(cx)
            .and_then(|panel| panel.read(cx).query_session(&self.source).ok())
        else {
            self.status = Some((
                t("Data source changed or disconnected").into(),
                Color::Error,
            ));
            cx.notify();
            return;
        };
        self.invalidate(cx);
        let request = self.request;
        let fields = self.fields.clone();
        #[cfg(test)]
        let audit = cx.global::<crate::tests::Audit>().0.clone();
        #[cfg(not(test))]
        let audit = paths::database_dir().join("database-audit.log");
        let deadline = cx.background_executor().timer(TIME_LIMIT);
        let secret = crate::read_secret(&session, credential, cx);
        self.running = Some(cx.spawn(async move |view, cx| {
            let mut budget = Budget::default();
            let work = async {
                let secret = secret.await?;
                for field in fields {
                    if !budget.can_request() {
                        return Ok(false);
                    }
                    ensure!(
                        session.active()
                            && view.read_with(cx, |view, cx| view.request == request
                                && view.panel(cx).is_some())?,
                        "Database session closed"
                    );
                    let task = Tokio::spawn_result(cx, {
                        let session = session.clone();
                        let secret = secret.clone();
                        let audit = audit.clone();
                        let operation = field.operation();
                        let options = field.view(&value);
                        async move {
                            Request::prepare(session, Actor::User, operation, audit)
                                .await?
                                .browse_table(secret, options)
                                .await
                        }
                    });
                    let result = task.await;
                    if let Ok(page) = &result {
                        budget.account(page);
                    }
                    view.update(cx, |view, cx| {
                        ensure!(
                            view.request == request && view.panel(cx).is_some(),
                            "Database session closed"
                        );
                        if view.selected.is_none()
                            && result.as_ref().is_ok_and(|page| !page.rows.is_empty())
                        {
                            view.selected = Some(view.results.len());
                        }
                        view.results.push((
                            field,
                            result.map_err(|error| t(&error.to_string()).to_owned()),
                        ));
                        cx.notify();
                        anyhow::Ok(())
                    })??;
                }
                anyhow::Ok(true)
            };
            let outcome = match select(Box::pin(work), deadline).await {
                Either::Left((outcome, _)) => outcome,
                Either::Right(_) => Err(anyhow!(t("Time limit reached · Partial results"))),
            };
            view.update(cx, |view, cx| {
                if view.request != request {
                    return;
                }
                view.running = None;
                view.status = Some(match outcome {
                    Ok(false) => (
                        t("Result limit reached · Partial results").into(),
                        Color::Warning,
                    ),
                    Ok(true)
                        if view.results.iter().any(|(_, result)| {
                            result.is_err()
                                || result
                                    .as_ref()
                                    .is_ok_and(|page| page.next.is_some() || page.truncated)
                        }) =>
                    {
                        (t("Partial results").into(), Color::Warning)
                    }
                    Ok(true) => (t("Search complete").into(), Color::Success),
                    Err(error) => (t(&error.to_string()).into(), Color::Error),
                });
                cx.notify();
            })
            .log_err();
        }));
        cx.notify();
    }

    fn open(&self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(panel) = self.panel(cx) else { return };
        if let Some((field, Ok(page))) = self.results.get(index) {
            console::open_new(
                panel,
                self.source.clone(),
                field.operation(),
                Some(page.clone()),
                window,
                cx,
            );
        }
    }

    fn command(&mut self, key: &str, window: &mut Window, cx: &mut Context<Self>) {
        if composing(&self.input, cx) {
            return;
        }
        match key {
            "escape" if self.running.is_some() => self.cancel(cx),
            "escape" => self.close(window, cx),
            "up" | "down" => {
                let hits = self
                    .results
                    .iter()
                    .enumerate()
                    .filter_map(|(index, (_, result))| {
                        result
                            .as_ref()
                            .is_ok_and(|page| !page.rows.is_empty())
                            .then_some(index)
                    })
                    .collect::<Vec<_>>();
                if let Some(current) = hits.iter().position(|index| self.selected == Some(*index)) {
                    let next = if key == "up" {
                        current.saturating_sub(1)
                    } else {
                        (current + 1).min(hits.len() - 1)
                    };
                    self.selected = hits.get(next).copied();
                    if let Some(selected) = self.selected {
                        let errors = self
                            .results
                            .iter()
                            .take(selected)
                            .filter(|(_, result)| result.is_err())
                            .count();
                        self.scroll.scroll_to_item(selected + errors);
                    }
                    cx.notify();
                }
            }
            "enter" => {
                if let Some(selected) = self.selected {
                    self.open(selected, window, cx);
                } else {
                    self.start(cx);
                }
            }
            _ => return,
        }
        cx.stop_propagation();
    }

    fn close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(search) = self.search.upgrade() {
            search.update(cx, |search, cx| search.close(window, cx));
        }
    }

    fn target_picker(&self, cx: &Context<Self>) -> impl IntoElement {
        let label = |source: &Source| {
            let database = if source.engine == Engine::Sqlite {
                "main"
            } else if source.database.is_empty() {
                &source.user
            } else {
                &source.database
            };
            format!("{}  ›  {database}", source.name)
        };
        let mut choices = Vec::new();
        if let Some(panel) = self.panel(cx) {
            let panel = panel.read(cx);
            for saved in &panel.sources {
                let Some(root) = panel.connections.get(&saved.source.id) else {
                    continue;
                };
                let source = root.session.source();
                if let Some(tree) = panel.databases.get(&source.id) {
                    choices.extend(
                        tree.sessions()
                            .filter(|session| {
                                panel
                                    .database_branch(session.source())
                                    .is_some_and(|branch| branch.loaded())
                            })
                            .map(|session| session.source().clone()),
                    );
                } else if source.engine.is_sql() && !source.lists_databases() {
                    choices.push(source.clone());
                }
            }
        }
        choices.sort_by_key(|source| (source.name.clone(), source.database.clone()));
        let value = label(&self.source);
        let current = self.source.clone();
        let view = cx.entity();
        ui::PopoverMenu::new("content-target")
            .trigger_with_tooltip(
                Button::new("content-source", value.clone())
                    .truncate(true)
                    .label_size(LabelSize::Small)
                    .start_icon(Icon::new(IconName::Database).size(IconSize::Small))
                    .end_icon(Icon::new(IconName::ChevronDown).size(IconSize::XSmall))
                    .disabled(self.running.is_some() || choices.len() < 2),
                Tooltip::text(value),
            )
            .menu(move |window, cx| {
                Some(ui::ContextMenu::build(window, cx, |mut menu, _, _| {
                    for source in &choices {
                        let view = view.clone();
                        let source = source.clone();
                        menu = menu.toggleable_entry(
                            label(&source),
                            source == current,
                            ui::IconPosition::Start,
                            None,
                            move |window, cx| {
                                let contents = view.read(cx);
                                if contents.running.is_some() || contents.source == source {
                                    return;
                                }
                                let Some(panel) = contents.panel(cx) else {
                                    return;
                                };
                                let value = contents.input.read(cx).text(cx);
                                let restore = contents
                                    .search
                                    .upgrade()
                                    .and_then(|search| search.read(cx).return_focus.clone());
                                panel.update(cx, |panel, cx| {
                                    if panel.tree_session(&source).is_err() {
                                        return;
                                    }
                                    panel.navigation.reset();
                                    panel.selected = Some(source.id);
                                    panel.refresh = None;
                                    if panel.database_branch(&source).is_some() {
                                        panel.select_branch(
                                            source.id,
                                            Some(source.database.clone()),
                                        );
                                    }
                                    panel.show_search(true, restore, window, cx);
                                    if let Some(input) = panel
                                        .search
                                        .as_ref()
                                        .and_then(|search| search.read(cx).contents.as_ref())
                                        .map(|contents| contents.read(cx).input.clone())
                                    {
                                        input.update(cx, |input, cx| {
                                            input.set_text(value.clone(), window, cx)
                                        });
                                    }
                                });
                            },
                        );
                    }
                    menu
                }))
            })
    }

    fn picker(&self, tables: bool, cx: &Context<Self>) -> impl IntoElement {
        let caption = if tables {
            self.table
                .clone()
                .unwrap_or_else(|| t("Choose table").into())
        } else {
            t("Choose columns").to_owned()
        };
        let view = cx.entity();
        let key = if tables { "tables" } else { "columns" };
        let disabled = self.running.is_some()
            || if tables {
                self.tables.is_empty()
            } else {
                self.columns.is_empty()
            };
        ui::PopoverMenu::new(key)
            .trigger(
                Button::new(
                    key,
                    SharedString::from(caption.chars().take(24).collect::<String>()),
                )
                .disabled(disabled)
                .label_size(LabelSize::Small)
                .start_icon(
                    Icon::new(if tables {
                        IconName::Table
                    } else {
                        IconName::Code
                    })
                    .size(IconSize::Small),
                )
                .end_icon(Icon::new(IconName::ChevronDown).size(IconSize::XSmall))
                .tooltip(Tooltip::text(caption)),
            )
            .menu(move |window, cx| {
                Some(ui::ContextMenu::build(window, cx, |mut menu, _, cx| {
                    let state = view.read(cx);
                    let options = if tables {
                        &state.tables
                    } else {
                        &state.columns
                    };
                    for option in options {
                        let view = view.clone();
                        let name = option.clone();
                        if tables {
                            menu = menu.entry(name.clone(), None, move |window, cx| {
                                view.update(cx, |view, cx| {
                                    view.load_table(name.clone(), window, cx)
                                });
                            });
                        } else if let Some(table) = &state.table {
                            let field = Field {
                                table: table.clone(),
                                column: name.clone(),
                            };
                            menu = menu.toggleable_entry(
                                name,
                                state.fields.contains(&field),
                                ui::IconPosition::Start,
                                None,
                                move |_, cx| {
                                    view.update(cx, |view, cx| view.toggle(field.clone(), cx));
                                },
                            );
                        }
                    }
                    menu
                }))
            })
    }
}

impl Render for Contents {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let busy = self.running.is_some();
        let mut list = v_flex()
            .id("content-groups")
            .track_scroll(&self.scroll)
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .gap_1();
        for (index, field) in self.fields.iter().enumerate() {
            let field = field.clone();
            let line = format!("{}  ›  {}", field.table, field.column);
            let result = self.results.get(index).map(|(_, result)| result);
            let mut group = h_flex()
                .gap_1()
                .flex_none()
                .child(
                    Label::new(line.clone())
                        .single_line()
                        .truncate_middle()
                        .flex_1()
                        .size(LabelSize::Small),
                )
                .id(("content-group", index))
                .when(self.selected == Some(index), |group| {
                    group.bg(cx.theme().colors().element_selected)
                })
                .tooltip(Tooltip::text(line));
            if let Some(Ok(page)) = result {
                let more = if page.next.is_some() || page.truncated {
                    "+"
                } else {
                    ""
                };
                group = group.child(
                    Button::new(
                        ("hit", index),
                        SharedString::from(format!("{}{more}", page.rows.len())),
                    )
                    .end_icon(Icon::new(IconName::ArrowUpRight).size(IconSize::XSmall))
                    .tooltip(Tooltip::text(t("Open matching rows")))
                    .disabled(page.rows.is_empty())
                    .on_click(cx.listener(move |view, _, window, cx| view.open(index, window, cx))),
                );
            }
            list = list.child(
                group.child(
                    IconButton::new(("remove-field", index), IconName::Close)
                        .aria_label(t("Remove column"))
                        .tooltip(Tooltip::text(t("Remove column")))
                        .disabled(busy)
                        .on_click(
                            cx.listener(move |view, _, _, cx| view.toggle(field.clone(), cx)),
                        ),
                ),
            );
            if let Some(Err(error)) = result {
                list = list.child(
                    Label::new(error.clone())
                        .size(LabelSize::Small)
                        .color(Color::Error),
                );
            }
        }
        v_flex()
            .flex_1()
            .min_h(rems(12.))
            .px_1()
            .gap_1()
            .key_context("DatabaseContentSearch")
            .capture_action(
                cx.listener(|view, _: &editor::actions::Cancel, window, cx| {
                    view.command("escape", window, cx)
                }),
            )
            .capture_action(
                cx.listener(|view, _: &editor::actions::Newline, window, cx| {
                    view.command("enter", window, cx)
                }),
            )
            .capture_action(
                cx.listener(|view, _: &menu::Cancel, window, cx| {
                    view.command("escape", window, cx)
                }),
            )
            .capture_action(
                cx.listener(|view, _: &menu::Confirm, window, cx| {
                    view.command("enter", window, cx)
                }),
            )
            .capture_action(cx.listener(|view, _: &menu::SelectNext, window, cx| {
                view.command("down", window, cx)
            }))
            .capture_action(cx.listener(|view, _: &menu::SelectPrevious, window, cx| {
                view.command("up", window, cx)
            }))
            .capture_key_down(cx.listener(|view, event: &KeyDownEvent, window, cx| {
                if !event.keystroke.modifiers.modified() {
                    view.command(&event.keystroke.key, window, cx);
                }
            }))
            .child(
                h_flex()
                    .gap_1()
                    .child(
                        Label::new(t("Find in table contents"))
                            .size(LabelSize::Small)
                            .flex_1(),
                    )
                    .child(
                        IconButton::new("close-content-search", IconName::Close)
                            .aria_label(t("Close"))
                            .tooltip(Tooltip::text(t("Close")))
                            .on_click(cx.listener(|view, _, window, cx| view.close(window, cx))),
                    ),
            )
            .child(self.target_picker(cx))
            .child(h_flex().child(connection::input(&self.input, cx)))
            .child(
                h_flex()
                    .flex_wrap()
                    .gap_1()
                    .child(self.picker(true, cx))
                    .child(self.picker(false, cx))
                    .when(self.lookup.is_some(), |row| row.child(SpinnerLabel::new())),
            )
            .child(
                Label::new(t("Loaded tables · May scan entire tables"))
                    .size(LabelSize::XSmall)
                    .color(Color::Warning),
            )
            .child(
                Label::new(t("8 columns · 25 rows each · 2 MiB · 15 s"))
                    .size(LabelSize::XSmall)
                    .color(Color::Muted),
            )
            .child(list)
            .when_some(self.status.clone(), |view, (message, color)| {
                view.child(Label::new(message).size(LabelSize::Small).color(color))
            })
            .child(
                h_flex()
                    .gap_1()
                    .flex_none()
                    .child(
                        Label::new(format!("{} / {}", self.results.len(), self.fields.len()))
                            .size(LabelSize::Small),
                    )
                    .child(div().flex_1())
                    .when(busy, |row| {
                        row.child(SpinnerLabel::new()).child(
                            Button::new("stop-content", t("Stop"))
                                .on_click(cx.listener(|view, _, _, cx| view.cancel(cx))),
                        )
                    })
                    .when(!busy, |row| {
                        row.child(
                            Button::new("scan", t("Search"))
                                .disabled(
                                    self.fields.is_empty()
                                        || self.input.read(cx).text(cx).is_empty(),
                                )
                                .style(ButtonStyle::Tinted(ui::TintColor::Accent))
                                .on_click(cx.listener(|view, _, _, cx| view.start(cx))),
                        )
                    }),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_search_bounds_requests_and_uses_literal_filter() {
        let mut budget = Budget::default();
        let field = Field {
            table: "订单.详情".into(),
            column: "name %".into(),
        };
        let view = field.view("%_中国'");
        assert_eq!(view.page_size, PAGE_SIZE);
        assert_eq!(view.filters.first().expect("filter").value, "%_中国'");
        assert_eq!(
            view.filters.first().expect("filter").operator,
            FilterOperator::Contains
        );
        for _ in 0..MAX_FIELDS {
            assert!(budget.can_request());
            budget.rows += PAGE_SIZE;
        }
        assert!(!budget.can_request());
        budget.rows = 0;
        budget.bytes = MAX_RESULT_BYTES - database_core::MAX_BYTES + 1;
        assert!(!budget.can_request());
    }
}

#[cfg(test)]
#[gpui::test]
async fn sqlite_content_search_is_explicit_limited_and_scoped_to_the_live_session(
    cx: &mut gpui::TestAppContext,
) {
    let directory = tempfile::tempdir().expect("fixture");
    let file = directory.path().join("fixture.sqlite");
    std::fs::File::create_new(&file).expect("fixture");
    let audit = directory.path().join("audit.log");
    let source = Source {
        route: Default::default(),
        id: Uuid::new_v4(),
        engine: Engine::Sqlite,
        name: "Sandbox".into(),
        host: String::new(),
        port: 0,
        user: String::new(),
        database: file.to_string_lossy().into_owned(),
        tls: false.into(),
        ca_cert: String::new(),
        production: false,
        read_only: false,
    };
    cx.executor().allow_parking();
    cx.update(|cx| {
        cx.set_global(crate::tests::Audit(audit.clone()));
        cx.bind_keys([
            gpui::KeyBinding::new("escape", editor::actions::Cancel, Some("Editor")),
            gpui::KeyBinding::new("enter", editor::actions::Newline, Some("Editor")),
            gpui::KeyBinding::new("down", menu::SelectNext, Some("Editor")),
            gpui::KeyBinding::new("up", menu::SelectPrevious, Some("Editor")),
        ]);
        gpui_tokio::init(cx);
    });
    let session = Session::new(source.clone(), Grant::None);
    cx.update(|cx| {
        Tokio::spawn_result(cx, {
            let session = session.clone();
            let audit = audit.clone();
            async move {
                for table in ["orders", "orders.2"] {
                    for sql in [
                        format!("CREATE TABLE \"{table}\" (id INTEGER PRIMARY KEY, note TEXT)"),
                        format!("INSERT INTO \"{table}\" VALUES (1, '含%_字符'), (2, '普通')"),
                    ] {
                        Request::prepare(
                            session.clone(),
                            Actor::User,
                            Operation::Query(sql),
                            audit.clone(),
                        )
                        .await?
                        .execute(Zeroizing::default(), true)
                        .await?;
                    }
                }
                anyhow::Ok(())
            }
        })
    })
    .await
    .expect("temporary SQLite schema");
    let (workspace, panel, cx) = crate::connection::tests::setup(cx).await;
    workspace.update_in(cx, |workspace, window, cx| {
        workspace.focus_panel::<DatabasePanel>(window, cx);
    });
    panel
        .update_in(cx, |panel, window, cx| {
            panel.sources.push(Saved {
                source: source.clone(),
                credential: false,
                group: String::new(),
            });
            panel.connect(source.clone(), String::new(), 0, window, cx);
            panel.refresh.take().expect("open catalog")
        })
        .await;
    cx.run_until_parked();
    let search = inline_search(&panel, &source, cx);
    let initial = std::fs::read(&audit).expect("local audit");
    panel.update_in(cx, |panel, window, cx| panel.focus.focus(window, cx));
    cx.simulate_keystrokes("o r d e r");
    assert!(panel.read_with(cx, |panel, _| panel.navigation.quick.is_some()));
    cx.run_until_parked();
    cx.simulate_keystrokes("down escape");
    cx.run_until_parked();
    assert!(panel.read_with(cx, |panel, _| panel.navigation.quick.is_none()));
    assert_eq!(std::fs::read(&audit).expect("audit"), initial);

    cx.dispatch_action(SearchObjects);
    cx.run_until_parked();
    let input = search.read_with(cx, |search, _| search.input.clone());
    input.update_in(cx, |input, window, cx| {
        assert!(input.focus_handle(cx).is_focused(window))
    });
    let mut old = None;
    for pattern in ["orders", "", "orders"] {
        input.update_in(cx, |input, window, cx| input.set_text(pattern, window, cx));
        cx.run_until_parked();
        if old.is_none() {
            old = Some(search.read_with(cx, |search, _| search.request));
        }
    }
    search.read_with(cx, |search, cx| {
        assert!(!search.current(old.expect("first generation"), cx))
    });
    cx.executor().advance_clock(Duration::from_millis(220));
    cx.run_until_parked();
    if let Some(task) = search.update(cx, |search, _| search.task.take()) {
        task.await;
    }
    cx.run_until_parked();
    search.read_with(cx, |search, _| {
        assert!(search.error.is_none(), "{:?}", search.error);
        assert_eq!(search.hits.len(), 2);
        assert_eq!(
            search.hits.first().expect("first exact match").name,
            "orders"
        );
    });
    cx.simulate_keystrokes("down");
    cx.run_until_parked();
    assert_eq!(search.read_with(cx, |view, _| view.selected), 1);
    cx.simulate_keystrokes("up");
    cx.run_until_parked();
    assert_eq!(search.read_with(cx, |view, _| view.selected), 0);
    cx.dispatch_action(RevealSearchResult);
    cx.run_until_parked();
    assert!(search.read_with(cx, |search, _| !search.filtering()));
    cx.dispatch_action(SearchObjects);
    cx.run_until_parked();
    assert!(search.read_with(cx, |search, _| search.displaying_recent
        && search.hits.len() == 1));
    let before_scan = std::fs::read(&audit).expect("audit");
    cx.dispatch_action(SearchContents);
    cx.run_until_parked();
    let view = search.read_with(cx, |search, _| search.contents.clone().expect("contents"));
    view.update_in(cx, |view, window, cx| {
        view.input
            .update(cx, |input, cx| input.set_text("%_", window, cx))
    });
    cx.run_until_parked();
    assert_eq!(std::fs::read(&audit).expect("audit"), before_scan);
    for table in ["orders", "orders.2"] {
        view.update_in(cx, |view, window, cx| {
            view.load_table(table.into(), window, cx);
            view.lookup.take().expect("columns")
        })
        .await;
        view.update(cx, |view, cx| {
            assert!(view.columns.iter().any(|column| column == "note"));
            view.toggle(
                Field {
                    table: table.into(),
                    column: "note".into(),
                },
                cx,
            );
        });
    }
    view.update(cx, |view, cx| {
        view.start(cx);
        view.cancel(cx);
        assert!(view.running.is_none());
        view.start(cx);
        view.running.take().expect("explicit search")
    })
    .await;
    cx.run_until_parked();
    view.read_with(cx, |view, _| {
        assert_eq!(view.results.len(), 2, "{:?}", view.status);
        assert_eq!(view.selected, Some(0));
        for (_, result) in &view.results {
            let page = result.as_ref().expect("bounded page");
            assert_eq!(page.rows.len(), 1);
            assert_eq!(
                page.rows
                    .first()
                    .and_then(|row| row.get(1))
                    .and_then(Option::as_deref),
                Some("含%_字符")
            );
            assert_eq!(
                page.table_view.as_ref().expect("filter").page_size,
                PAGE_SIZE
            );
        }
    });
    cx.simulate_keystrokes("down");
    cx.run_until_parked();
    assert_eq!(view.read_with(cx, |view, _| view.selected), Some(1));
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    assert!(workspace.read_with(cx, |workspace, cx| {
        workspace
            .active_item(cx)
            .is_some_and(|item| item.tab_content_text(0, cx).contains("orders.2"))
    }));
    panel.update(cx, |panel, cx| {
        panel.disconnect(source.id);
        cx.notify();
    });
    cx.run_until_parked();
    assert!(view.read_with(cx, |view, cx| view.panel(cx).is_none()));
    assert!(search.read_with(cx, |search, cx| !search.current(search.request, cx)));
}
