use super::*;
use crate::connection;
use database_core::{Actor, Session};
use gpui::{DismissEvent, Subscription, WeakEntity};
use ui::{ListItem, PopoverMenu, ScrollableHandle as _, t};

struct Databases {
    console: WeakEntity<Console>,
    session: Session,
    origin: uuid::Uuid,
    generation: u64,
    credential: bool,
    current: String,
    selected: usize,
    scroll: gpui::UniformListScrollHandle,
    search: Entity<Editor>,
    rows: Vec<String>,
    next: Option<u64>,
    error: Option<String>,
    pending: Option<Task<()>>,
    _subscription: Subscription,
}

impl Drop for Databases {
    fn drop(&mut self) {
        self.session.close();
    }
}

impl Focusable for Databases {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.search.focus_handle(cx)
    }
}

impl EventEmitter<DismissEvent> for Databases {}

impl Databases {
    fn current_target(&self, cx: &App) -> bool {
        self.session.active()
            && self.console.upgrade().is_some_and(|view| {
                let view = view.read(cx);
                view.binding.as_deref() == Some(&self.origin) && view.can_switch(cx)
            })
    }

    fn load(&mut self, cursor: u64, window: &mut Window, cx: &mut Context<Self>) {
        if !self.current_target(cx) {
            cx.emit(DismissEvent);
            return;
        }
        self.error = None;
        self.next = None;
        if cursor == 0 {
            self.rows.clear();
            self.selected = 0;
            self.scroll.set_offset(point(px(0.), px(0.)));
        }
        self.generation += 1;
        let generation = self.generation;
        let request = DatabasePanel::execute(
            self.session.clone(),
            self.credential,
            None,
            Operation::Catalog {
                filter: self.search.read(cx).text(cx),
                cursor,
            },
            Actor::User,
            false,
            window,
            cx,
        );
        self.pending = Some(cx.spawn(async move |this, cx| {
            let result = request.await;
            this.update(cx, |this, cx| {
                if generation != this.generation {
                    return;
                }
                this.pending = None;
                if !this.current_target(cx) {
                    cx.emit(DismissEvent);
                    return;
                }
                match result {
                    Ok(page) if !page.truncated => {
                        this.rows.extend(
                            page.rows
                                .into_iter()
                                .filter_map(|row| row.into_iter().next().flatten()),
                        );
                        if cursor == 0 {
                            this.selected = this
                                .rows
                                .iter()
                                .position(|name| name == &this.current)
                                .unwrap_or_default();
                            this.scroll
                                .scroll_to_item(this.selected, ScrollStrategy::Nearest);
                        }
                        this.next = page.next.filter(|next| *next > cursor);
                    }
                    Ok(_) => this.error = Some(t("Object list truncated").into()),
                    Err(error) => this.error = Some(t(&error.to_string()).to_owned()),
                }
                cx.notify();
            })
            .log_err();
        }));
        cx.notify();
    }

    fn choose(&mut self, name: String, window: &mut Window, cx: &mut Context<Self>) {
        if !self.current_target(cx) || !self.rows.contains(&name) {
            return;
        }
        cx.emit(DismissEvent);
        self.console
            .update(cx, |console, cx| console.switch_target(name, window, cx))
            .log_err();
    }
}

impl Render for Databases {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let list = gpui::uniform_list(
            "database-list",
            self.rows.len(),
            cx.processor(|this, range: Range<usize>, _, cx| {
                range
                    .filter_map(|index| {
                        let name = this.rows.get(index)?.clone();
                        Some(
                            ListItem::new(("target", index))
                                .height(rems(1.75))
                                .toggle_state(this.selected == index)
                                .start_slot(
                                    Icon::new(IconName::Database)
                                        .size(IconSize::Small)
                                        .color(Color::Muted),
                                )
                                .child(Label::new(name.clone()).single_line().truncate())
                                .when(name == this.current, |row| {
                                    row.end_slot(
                                        Icon::new(IconName::Check)
                                            .color(Color::Accent)
                                            .size(IconSize::Small),
                                    )
                                })
                                .tooltip(Tooltip::text(name.clone()))
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.choose(name.clone(), window, cx)
                                })),
                        )
                    })
                    .collect()
            }),
        )
        .track_scroll(&self.scroll)
        .h(rems(1.75 * self.rows.len().min(10) as f32))
        .w_full();
        v_flex()
            .w(rems(19.))
            .p_1()
            .gap_1()
            .elevation_3(cx)
            .on_mouse_down_out(cx.listener(|_, _, _, cx| cx.emit(DismissEvent)))
            .capture_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                if event.keystroke.modifiers.modified() || sql::composing(&this.search, window, cx)
                {
                    return;
                }
                match event.keystroke.key.as_str() {
                    "escape" => cx.emit(DismissEvent),
                    _ if !this.search.focus_handle(cx).contains_focused(window, cx) => return,
                    "up" | "down" if !this.rows.is_empty() => {
                        this.selected = if event.keystroke.key == "up" {
                            this.selected.saturating_sub(1)
                        } else {
                            (this.selected + 1).min(this.rows.len() - 1)
                        };
                        this.scroll
                            .scroll_to_item(this.selected, ScrollStrategy::Nearest);
                        cx.notify();
                    }
                    "enter" => {
                        if let Some(name) = this.rows.get(this.selected).cloned() {
                            this.choose(name, window, cx);
                        }
                    }
                    _ => return,
                }
                cx.stop_propagation();
            }))
            .child(h_flex().child(connection::input(&self.search, cx)))
            .when(!self.rows.is_empty(), |view| view.child(list))
            .when(self.pending.is_some(), |view| {
                view.child(SpinnerLabel::new())
            })
            .when_some(self.error.clone(), |view, error| {
                view.child(Label::new(error).color(Color::Error))
            })
            .when(
                self.rows.is_empty() && self.pending.is_none() && self.error.is_none(),
                |view| view.child(Label::new(t("No matching objects")).color(Color::Muted)),
            )
            .when_some(self.next, |view, cursor| {
                view.child(Button::new("more-databases", t("Next page")).on_click(
                    cx.listener(move |this, _, window, cx| this.load(cursor, window, cx)),
                ))
            })
    }
}

impl Console {
    fn can_switch(&self, cx: &App) -> bool {
        !self.is_definition()
            && self.running.is_none()
            && !self.has_drafts()
            && !self.execution.manual()
            && self.exporting.is_none()
            && self.target_active(cx)
    }

    pub(super) fn database_selector(&self, cx: &Context<Self>) -> impl IntoElement {
        let console = cx.weak_entity();
        let current = self.source.database.clone();
        let label = if current.is_empty() {
            format!("{} / {}", self.source.name, t("Select database"))
        } else {
            format!("{} / {}", self.source.name, current)
        };
        let panel = self.panel.clone();
        let source = self.source.clone();
        div().max_w(rems(15.)).min_w_0().overflow_hidden().child(
            PopoverMenu::new("select-database")
                .trigger_with_tooltip(
                    Button::new("query-database", label)
                        .start_icon(Icon::new(IconName::Database).size(IconSize::Small))
                        .end_icon(Icon::new(IconName::ChevronDown).size(IconSize::Small))
                        .disabled(!self.can_switch(cx)),
                    Tooltip::text(if self.execution.manual() {
                        t("Finish the current transaction first").to_owned()
                    } else {
                        self.target()
                    }),
                )
                .menu(move |window, cx| {
                    let (active, credential) = panel.read(cx).query_session(&source).ok()?;
                    let session = active.database_probe(String::new()).log_err()?;
                    let search = cx.new(|cx| {
                        let mut editor = Editor::single_line(window, cx);
                        editor.set_show_edit_predictions(Some(false), window, cx);
                        editor.set_placeholder_text(t("Filter databases"), window, cx);
                        editor
                    });
                    Some(cx.new(|cx| {
                        let subscription = cx.subscribe_in(
                            &search,
                            window,
                            |this: &mut Databases, _, event, window, cx| {
                                if matches!(event, editor::EditorEvent::BufferEdited) {
                                    this.generation += 1;
                                    this.rows.clear();
                                    this.next = None;
                                    this.error = None;
                                    let delay = cx
                                        .background_executor()
                                        .timer(std::time::Duration::from_millis(140));
                                    this.pending =
                                        Some(cx.spawn_in(window, async move |this, cx| {
                                            delay.await;
                                            this.update_in(cx, |this, window, cx| {
                                                this.load(0, window, cx)
                                            })
                                            .log_err();
                                        }));
                                    cx.notify();
                                }
                            },
                        );
                        let mut picker = Databases {
                            console: console.clone(),
                            session,
                            origin: active.id,
                            generation: 0,
                            credential,
                            current: current.clone(),
                            selected: 0,
                            scroll: gpui::UniformListScrollHandle::new(),
                            search,
                            rows: vec![],
                            next: None,
                            error: None,
                            pending: None,
                            _subscription: subscription,
                        };
                        picker.load(0, window, cx);
                        picker
                    }))
                }),
        )
    }

    fn use_binding(
        &mut self,
        source: Source,
        binding: Arc<uuid::Uuid>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.park_result();
        self.binding = Some(binding);
        self.source = source;
        self.object = None;
        self.field = None;
        self.operation = Operation::Query(String::new());
        self.execution.change_binding();
        self.navigation = Default::default();
        self.finder = None;
        self.page = None;
        self.grid_columns = None;
        self.previous.clear();
        self.browse_location = None;
        self.selection = None;
        self.detail = None;
        self.clear_browse_state();
        self.elapsed = None;
        self.export_status = None;
        self.error = None;
        self.install_completions(cx);
        self.refresh_sql(window, cx);
        self.editor.focus_handle(cx).focus(window, cx);
        self.output_mode = OutputMode::Split;
        self.interaction = cx.new(|cx| TableInteractionState::new(cx));
        cx.notify();
    }

    pub(super) fn can_rebind(&self, cx: &App) -> bool {
        if self.query_number.is_none()
            || self.target_active(cx)
            || self.running.is_some()
            || self.has_drafts()
            || self.execution.manual()
            || self.exporting.is_some()
        {
            return false;
        }
        let panel = self.panel.read(cx);
        let Some(connection) = panel.connections.get(&self.source.id) else {
            return false;
        };
        let current = &connection.session;
        if !current.active() {
            return false;
        }
        if current.source() == &self.source {
            return true;
        }
        if !matches!(self.source.engine, Engine::Mysql | Engine::Mariadb) {
            return false;
        }
        let mut source = current.source().clone();
        source.database.clone_from(&self.source.database);
        source == self.source
    }

    pub(super) fn rebind(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.can_rebind(cx) {
            return;
        }
        let source = self.source.clone();
        match self.panel.update(cx, |panel, _| panel.bind_query(&source)) {
            Ok(binding) => self.use_binding(source, binding, window, cx),
            Err(error) => {
                self.error = Some(t(&error.to_string()).to_owned().into());
                cx.notify();
            }
        }
    }

    pub(super) fn switch_target(
        &mut self,
        database: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.can_switch(cx) || database.is_empty() || database == self.source.database {
            return;
        }
        let Ok((current, credential)) = self.panel.read(cx).query_session(&self.source) else {
            return;
        };
        let Ok(target) = current.database_probe(database) else {
            self.error = Some(t("Cannot switch databases").into());
            cx.notify();
            return;
        };
        let source = target.source().clone();
        let request = DatabasePanel::execute(
            target.clone(),
            credential,
            None,
            Operation::Catalog {
                filter: String::new(),
                cursor: 0,
            },
            Actor::User,
            false,
            window,
            cx,
        );
        self.running = Some(cx.spawn_in(window, async move |this, cx| {
            let result = request.await;
            target.close();
            this.update_in(cx, |this, window, cx| {
                this.running = None;
                let change = result.and_then(|page| {
                    anyhow::ensure!(
                        current.active() && this.can_switch(cx),
                        "Data source changed or disconnected"
                    );
                    this.panel.update(cx, |panel, cx| {
                        let binding = panel.bind_query(&source)?;
                        panel.invalidate_metadata(&source);
                        if let Some(connection) = panel.connection_for_mut(&source) {
                            connection.page = page;
                        }
                        cx.notify();
                        anyhow::Ok(binding)
                    })
                });
                match change {
                    Ok(binding) => this.use_binding(source, binding, window, cx),
                    Err(error) => this.error = Some(t(&error.to_string()).to_owned().into()),
                }
                cx.notify();
            })
            .log_err();
        }));
        cx.notify();
    }
}

#[cfg(test)]
#[gpui::test]
fn database_picker_dismisses_only_on_outside_click_or_escape(cx: &mut gpui::TestAppContext) {
    use std::{cell::Cell, rc::Rc};
    cx.update(|cx| {
        let settings = settings::SettingsStore::test(cx);
        cx.set_global(settings);
        theme_settings::init(theme::LoadThemes::JustBase, cx);
        editor::init(cx);
    });
    let source = Source {
        id: uuid::Uuid::new_v4(),
        name: "Picker".into(),
        engine: Engine::Mysql,
        host: String::new(),
        port: 0,
        user: String::new(),
        database: String::new(),
        tls: false.into(),
        route: Default::default(),
        ca_cert: String::new(),
        read_only: true,
        production: false,
    };
    let dismissed = Rc::new(Cell::new(0));
    let (picker, cx) = cx.add_window_view(|window, cx| {
        let dismissed = dismissed.clone();
        Databases {
            console: WeakEntity::new_invalid(),
            session: Session::new(source, database_core::Grant::None),
            origin: uuid::Uuid::new_v4(),
            generation: 0,
            credential: false,
            current: String::new(),
            selected: 0,
            scroll: Default::default(),
            search: cx.new(|cx| Editor::single_line(window, cx)),
            rows: vec![],
            next: None,
            error: None,
            pending: None,
            _subscription: cx.subscribe(&cx.entity(), move |_, _, _: &DismissEvent, _| {
                dismissed.set(dismissed.get() + 1);
            }),
        }
    });
    cx.focus(&picker);
    cx.run_until_parked();
    cx.simulate_click(point(px(16.), px(16.)), gpui::Modifiers::none());
    assert_eq!(dismissed.get(), 0);
    cx.simulate_keystrokes("escape");
    assert_eq!(dismissed.get(), 1);
    cx.simulate_click(point(px(600.), px(400.)), gpui::Modifiers::none());
    assert_eq!(dismissed.get(), 2);
}

#[cfg(test)]
pub(crate) async fn test_targets(
    panel: &Entity<DatabasePanel>,
    source: &Source,
    cx: &mut gpui::VisualTestContext,
) {
    async fn finish(console: &Entity<Console>, cx: &mut gpui::VisualTestContext) {
        if let Some(task) = console.update(cx, |view, _| view.running.take()) {
            task.await;
        }
        cx.run_until_parked();
    }
    async fn verify(
        console: &Entity<Console>,
        value: &str,
        column: &str,
        cx: &mut gpui::VisualTestContext,
    ) {
        console.update_in(cx, |view, window, cx| view.run(false, false, window, cx));
        finish(console, cx).await;
        let (panel, source) = console.read_with(cx, |view, cx| {
            assert!(view.error.is_none(), "{:?}", view.error);
            assert_eq!(
                view.page
                    .as_ref()
                    .and_then(|page| page.rows.first()?.first()?.as_deref()),
                Some(value)
            );
            assert!(view.target_active(cx));
            (view.panel.clone(), view.source.clone())
        });
        cx.update(|window, cx| DatabasePanel::catalog(panel.clone(), source.clone(), window, cx))
            .await
            .expect("target catalog");
        let columns = cx
            .update(|window, cx| {
                DatabasePanel::columns(panel, source, "target_probe".into(), window, cx)
            })
            .await
            .expect("target columns");
        assert!(columns.iter().any(|(name, _)| name == column));
    }
    let workspace = panel
        .read_with(cx, |panel, _| panel.workspace.upgrade())
        .expect("workspace");
    let query = "SELECT marker FROM target_probe";
    let open_tab = |cx: &mut gpui::VisualTestContext| {
        cx.update(|window, cx| {
            open(
                panel.clone(),
                source.clone(),
                Operation::Query(query.into()),
                None,
                window,
                cx,
            )
        });
        cx.run_until_parked();
        workspace
            .read_with(cx, |workspace, cx| workspace.active_item_as::<Console>(cx))
            .expect("query console")
    };
    let first = open_tab(cx);
    let second = open_tab(cx);
    assert_ne!(first.entity_id(), second.entity_id());
    verify(&first, "17", "primary_field", cx).await;
    verify(&second, "17", "primary_field", cx).await;
    first.update_in(cx, |view, window, cx| view.start_transaction(window, cx));
    finish(&first, cx).await;
    first.update_in(cx, |view, window, cx| {
        assert!(view.execution.manual());
        view.switch_target("luma_secondary".into(), window, cx);
        assert!(view.running.is_none());
        assert_eq!(view.source.database, "luma");
    });
    second.update_in(cx, |view, window, cx| {
        view.switch_target("luma_secondary".into(), window, cx)
    });
    finish(&second, cx).await;
    second.read_with(cx, |view, cx| {
        assert!(view.error.is_none(), "{:?}", view.error);
        assert!(view.page.is_none() && view.selection.is_none());
        assert_eq!(view.source.database, "luma_secondary");
        assert_eq!(view.editor.read(cx).text(cx), query);
        assert!(!view.may_attach(cx));
        let session = panel
            .read(cx)
            .query_session(&view.source)
            .expect("second target")
            .0;
        assert_eq!(session.grant(), database_core::Grant::None);
        assert!(session.configured_source().lists_databases());
    });
    second.update(cx, |view, cx| {
        view.select_result(0, cx);
        assert!(view.stale_result(cx));
        assert!(!view.has_query_pages() && !view.may_attach(cx));
        assert_eq!(
            view.page
                .as_deref()
                .and_then(|page| page.rows.first()?.first()?.as_deref()),
            Some("17")
        );
    });
    verify(&second, "29", "secondary_field", cx).await;
    verify(&first, "17", "primary_field", cx).await;
    second.update_in(cx, |view, window, cx| {
        view.switch_target("does_not_exist".into(), window, cx)
    });
    finish(&second, cx).await;
    second.read_with(cx, |view, _| {
        assert!(view.error.is_some() && view.page.is_some());
        assert_eq!(view.source.database, "luma_secondary");
    });
    let other = second.read_with(cx, |view, _| view.source.clone());
    panel
        .update_in(cx, |panel, window, cx| {
            panel.toggle_database(other.clone(), window, cx);
            panel
                .take_branch_task(&other)
                .expect("load second database")
        })
        .await;
    let target = crate::tests::test_target(panel, cx);
    for option in ["Metadata only", "Revoke"] {
        panel.update_in(cx, |panel, window, cx| {
            panel.review_access(other.clone(), target.clone(), window, cx)
        });
        cx.simulate_prompt_answer(option);
        cx.run_until_parked();
        assert!(first.read_with(cx, |view, cx| view.target_active(cx)
            && view.execution.manual()));
    }
    panel.update_in(cx, |panel, window, cx| {
        panel.toggle_database(other, window, cx);
        panel.select_branch(source.id, Some(source.database.clone()));
    });
    first.update_in(cx, |view, window, cx| {
        view.end_transaction(false, window, cx)
    });
    finish(&first, cx).await;
    assert!(!first.read_with(cx, |view, _| view.execution.manual()));
    assert!(panel.read_with(cx, |panel, _| panel.session(source).is_ok()));
}

#[cfg(test)]
#[gpui::test]
async fn reconnect_retains_the_sql_draft_and_seals_old_pages(cx: &mut gpui::TestAppContext) {
    use super::execution::tests::{sqlite_console, wait};
    use database_core::Grant;

    let directory = tempfile::tempdir().expect("isolated database");
    let (console, cx) = sqlite_console(cx, &directory, Grant::None).await;
    console.update_in(cx, |view, window, cx| view.run(false, false, window, cx));
    wait(&console, cx, None);
    let (panel, source, binding) = console.read_with(cx, |view, _| {
        (
            view.panel.clone(),
            view.source.clone(),
            view.binding.clone(),
        )
    });
    let mut connection = panel.update(cx, |panel, cx| {
        let connection = panel
            .connections
            .remove(&source.id)
            .expect("test connection");
        connection.session.close();
        cx.notify();
        connection
    });
    cx.run_until_parked();
    console.read_with(cx, |view, cx| {
        assert!(view.stale_result(cx));
        assert!(!view.may_attach(cx));
        assert!(!view.can_rebind(cx));
        assert_eq!(view.editor.read(cx).text(cx), "SELECT 1");
    });
    connection.session = Session::new(source.clone(), Grant::None);
    panel.update(cx, |panel, cx| {
        panel.connections.insert(source.id, connection);
        cx.notify();
    });
    cx.run_until_parked();
    console.update_in(cx, |view, window, cx| {
        assert!(view.can_rebind(cx));
        assert!(!view.target_active(cx));
        view.rebind(window, cx);
        assert_ne!(binding, view.binding);
        assert!(view.target_active(cx));
        assert_eq!(view.editor.read(cx).text(cx), "SELECT 1");
        assert!(view.running.is_none() && view.page.is_none());
        view.select_result(0, cx);
        assert!(view.stale_result(cx) && !view.has_query_pages() && !view.may_attach(cx));
        assert!(view.page.is_some());
        view.turn_query_page(true, window, cx);
        assert!(view.running.is_none());
    });
    assert!(!cx.has_pending_prompt());
}
