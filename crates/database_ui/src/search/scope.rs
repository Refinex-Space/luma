use super::*;

impl Hit {
    pub(super) fn path(&self, source: &Source) -> String {
        let mut path = vec![source.name.as_str()];
        if self.kind != "DATABASE" {
            path.extend(self.database.as_deref());
        }
        path.extend(self.schema.as_deref());
        path.extend(self.parent.as_deref());
        if !self.active {
            path.push(t("SQL draft"));
        }
        path.join("  ›  ")
    }

    fn qualified_name(&self, engine: Engine) -> Option<String> {
        let (scope, delimiter) = match engine {
            Engine::Postgres | Engine::Sqlite => (self.schema.as_deref(), '"'),
            Engine::Mysql | Engine::Mariadb if self.kind == "DATABASE" => (None, '`'),
            Engine::Mysql | Engine::Mariadb => (self.database.as_deref(), '`'),
            _ => return None,
        };
        Some(
            scope
                .into_iter()
                .chain(self.parent.as_deref())
                .chain(std::iter::once(self.name.as_str()))
                .map(|part| {
                    format!(
                        "{delimiter}{}{delimiter}",
                        part.replace(delimiter, &format!("{delimiter}{delimiter}"))
                    )
                })
                .collect::<Vec<_>>()
                .join("."),
        )
    }

    pub(super) fn qualified_draft(&self) -> String {
        let quote = |name: &str| format!("\"{}\"", name.replace('"', "\"\""));
        let schema = quote(self.schema.as_deref().unwrap_or_default());
        let table = quote(self.parent.as_deref().unwrap_or(&self.name));
        if matches!(self.kind.as_str(), "FUNCTION" | "PROCEDURE") {
            let literal = |name: &str| name.replace('\\', "\\\\").replace('\'', "''");
            return format!(
                "SELECT routine_schema, routine_name, routine_type FROM information_schema.routines WHERE routine_schema = E'{}' AND routine_name = E'{}'",
                literal(self.schema.as_deref().unwrap_or_default()),
                literal(&self.name)
            );
        }
        let selection = if self.parent.is_some() {
            quote(&self.name)
        } else {
            "*".into()
        };
        format!(
            "SELECT {selection} FROM {schema}.{table} LIMIT {}",
            database_core::MAX_ROWS
        )
    }
}

fn type_label(kind: SearchKind) -> &'static str {
    match kind {
        SearchKind::All => t("All types"),
        SearchKind::Database => t("Database"),
        SearchKind::Table => t("Table"),
        SearchKind::View => t("View"),
        SearchKind::Column => t("Column"),
        SearchKind::Routine => t("Routines"),
    }
}

impl DatabasePanel {
    pub(crate) fn show_search(
        &mut self,
        contents: bool,
        return_focus: Option<FocusHandle>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.source_filter = None;
        self.navigation.quick = None;
        if self.selected.is_none()
            && let Some(saved) = self
                .sources
                .iter()
                .find(|saved| self.connections.contains_key(&saved.source.id))
        {
            self.selected = Some(saved.source.id);
        }
        self.sync_search(window, cx);
        let Some(search) = self.search.clone() else {
            self.error(t("Connect the data source first"));
            cx.notify();
            return;
        };
        let target = self
            .selected
            .and_then(|id| self.active_connection(id))
            .map(|connection| connection.session.source().clone());
        let content_view = if contents {
            let Some(source) =
                target.filter(|source| source.engine.is_sql() && !source.lists_databases())
            else {
                self.error(t("Select a connected SQL database first"));
                cx.notify();
                return;
            };
            let Ok(binding) = self.bind_query(&source) else {
                self.error(t("Data source changed or disconnected"));
                cx.notify();
                return;
            };
            let names = self
                .tree_connection(&source)
                .map(|connection| {
                    connection
                        .page
                        .rows
                        .iter()
                        .filter_map(|row| row.first()?.clone())
                        .collect()
                })
                .unwrap_or_default();
            Some(cx.new(|cx| {
                contents::Contents::new(search.downgrade(), source, binding, names, window, cx)
            }))
        } else {
            None
        };
        self.status = None;
        search.update(cx, |search, cx| {
            search.return_focus = return_focus;
            search.contents = content_view;
            if let Some(contents) = &search.contents {
                contents.read(cx).input.focus_handle(cx).focus(window, cx);
                search.interrupt();
            } else {
                search.input.focus_handle(cx).focus(window, cx);
                if search.query.is_empty() && !search.recent.is_empty() {
                    search.show_recent(window, cx);
                } else if search.next.is_some() && search.task.is_none() && search.hits.is_empty() {
                    search.restart(window, cx);
                }
            }
            cx.notify();
        });
        cx.notify();
    }
}

impl Search {
    pub(super) fn close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.contents.take().is_some() {
            self.restart(window, cx);
            self.input.focus_handle(cx).focus(window, cx);
            return;
        }
        self.clear(window, cx);
        if let Some(focus) = self.return_focus.take() {
            focus.focus(window, cx);
        } else if let Some(panel) = self.panel.upgrade() {
            panel.focus_handle(cx).focus(window, cx);
        }
    }

    fn show_recent(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.clear(window, cx);
        self.kind = SearchKind::All;
        self.database = None;
        self.displaying_recent = true;
        self.hits = self.recent.clone();
        self.input.focus_handle(cx).focus(window, cx);
        cx.notify();
    }

    fn select_scope(
        &mut self,
        database: Option<String>,
        kind: SearchKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.database = database;
        self.kind = kind;
        self.input.focus_handle(cx).focus(window, cx);
        self.restart(window, cx);
    }

    pub(super) fn scope_bar(&self, cx: &Context<Self>) -> impl IntoElement {
        let engine = self.session.source().engine;
        let mysql = matches!(engine, Engine::Mysql | Engine::Mariadb);
        let mut options = std::collections::BTreeSet::new();
        let mut sources = Vec::new();
        if let Some(panel) = self.panel.upgrade() {
            let panel = panel.read(cx);
            for saved in &panel.sources {
                if panel.connections.contains_key(&saved.source.id) {
                    sources.push((saved.source.id, saved.source.name.clone()));
                }
            }
            if mysql && let Some(root) = panel.connections.get(&self.session.source().id) {
                for database in root.page.rows.iter().filter_map(|row| row.first()?.clone()) {
                    options.insert(database);
                }
                if let Some(active) = panel.active_connection(self.session.source().id)
                    && !active.session.source().database.is_empty()
                {
                    options.insert(active.session.source().database.clone());
                }
            }
        }
        if engine == Engine::Postgres {
            options.extend(
                self.hits
                    .iter()
                    .chain(&self.recent)
                    .filter_map(|hit| hit.schema.clone()),
            );
        }
        options.extend(self.database.clone());
        let label = self.database.clone().unwrap_or_else(|| {
            if mysql {
                t("All databases")
            } else if engine == Engine::Postgres {
                t("All schemas")
            } else if engine == Engine::Sqlite {
                "main"
            } else {
                engine.label()
            }
            .to_owned()
        });
        let search = cx.entity();
        let active = self.session.source().id;
        let kind = self.kind;
        let scope = self.database.clone();
        h_flex()
            .px_1()
            .gap_1()
            .w_full()
            .flex_none()
            .child(
                ui::PopoverMenu::new("object-scope")
                    .trigger_with_tooltip(
                        Button::new("scope", SharedString::from(label.clone()))
                            .label_size(LabelSize::Small)
                            .truncate(true)
                            .start_icon(Icon::new(IconName::Database).size(IconSize::Small))
                            .end_icon(Icon::new(IconName::ChevronDown).size(IconSize::XSmall)),
                        Tooltip::text(format!("{} · {label}", self.session.source().name)),
                    )
                    .menu({
                        let search = search.clone();
                        let scope = scope.clone();
                        move |window, cx| {
                            Some(ui::ContextMenu::build(window, cx, |mut menu, _, _| {
                                for (id, name) in &sources {
                                    let search = search.clone();
                                    let id = *id;
                                    menu = menu.toggleable_entry(
                                        name.clone(),
                                        id == active,
                                        ui::IconPosition::Start,
                                        None,
                                        move |window, cx| {
                                            if id == active {
                                                return;
                                            }
                                            let state = search.read(cx);
                                            let query = state.query.clone();
                                            let focus = state.return_focus.clone();
                                            let Some(panel) = state.panel.upgrade() else {
                                                return;
                                            };
                                            panel.update(cx, |panel, cx| {
                                                if !panel.connections.contains_key(&id) {
                                                    return;
                                                }
                                                panel.navigation.reset();
                                                panel.selected = Some(id);
                                                panel.refresh = None;
                                                panel.show_search(false, focus, window, cx);
                                                if let Some(search) = &panel.search {
                                                    search.read(cx).input.clone().update(
                                                        cx,
                                                        |editor, cx| {
                                                            editor.set_text(
                                                                query.clone(),
                                                                window,
                                                                cx,
                                                            )
                                                        },
                                                    );
                                                }
                                            });
                                        },
                                    );
                                }
                                if mysql || engine == Engine::Postgres {
                                    menu = menu.separator();
                                    for option in std::iter::once(None)
                                        .chain(options.iter().cloned().map(Some))
                                    {
                                        let search = search.clone();
                                        let title = option.clone().unwrap_or_else(|| {
                                            if mysql {
                                                t("All databases")
                                            } else {
                                                t("All schemas")
                                            }
                                            .to_owned()
                                        });
                                        menu = menu.toggleable_entry(
                                            title,
                                            scope == option,
                                            ui::IconPosition::Start,
                                            None,
                                            move |window, cx| {
                                                search.update(cx, |search, cx| {
                                                    search.select_scope(
                                                        option.clone(),
                                                        kind,
                                                        window,
                                                        cx,
                                                    )
                                                });
                                            },
                                        );
                                    }
                                }
                                menu
                            }))
                        }
                    }),
            )
            .when(engine.is_sql(), |row| {
                row.child(
                    ui::PopoverMenu::new("object-kind")
                        .trigger(
                            Button::new("kind", type_label(kind))
                                .label_size(LabelSize::Small)
                                .end_icon(Icon::new(IconName::ChevronDown).size(IconSize::XSmall)),
                        )
                        .menu(move |window, cx| {
                            Some(ui::ContextMenu::build(window, cx, |mut menu, _, _| {
                                for option in [
                                    SearchKind::All,
                                    SearchKind::Table,
                                    SearchKind::View,
                                    SearchKind::Column,
                                    SearchKind::Routine,
                                    SearchKind::Database,
                                ] {
                                    if option == SearchKind::Database && !mysql
                                        || option == SearchKind::Routine && engine == Engine::Sqlite
                                    {
                                        continue;
                                    }
                                    let search = search.clone();
                                    let scope = scope.clone();
                                    menu = menu.toggleable_entry(
                                        type_label(option),
                                        option == kind,
                                        ui::IconPosition::Start,
                                        None,
                                        move |window, cx| {
                                            search.update(cx, |search, cx| {
                                                search.select_scope(
                                                    scope.clone(),
                                                    option,
                                                    window,
                                                    cx,
                                                )
                                            });
                                        },
                                    );
                                }
                                menu
                            }))
                        }),
                )
            })
            .child(div().flex_1())
            .when(!self.recent.is_empty(), |row| {
                row.child(
                    IconButton::new("recent", IconName::Clock)
                        .aria_label(t("Recent objects"))
                        .tooltip(Tooltip::text(t("Recent objects")))
                        .toggle_state(self.displaying_recent)
                        .on_click(
                            cx.listener(|search, _, window, cx| search.show_recent(window, cx)),
                        ),
                )
            })
    }

    pub(super) fn hit_actions(&self, cx: &Context<Self>) -> impl IntoElement {
        let recent = self.displaying_recent;
        let active = self.hits.get(self.selected).is_some_and(|hit| hit.active);
        let label = if !active {
            t("Open qualified SQL draft")
        } else if self
            .hits
            .get(self.selected)
            .is_some_and(|hit| hit.parent.is_some())
        {
            t("Open table in new tab")
        } else {
            t("Open in new tab")
        };
        h_flex()
            .w_full()
            .px_1()
            .gap_1()
            .flex_none()
            .child(
                Label::new(if recent {
                    t("Recent objects")
                } else if self.cached {
                    t("Cached")
                } else {
                    t("Server")
                })
                .size(LabelSize::XSmall)
                .color(Color::Muted),
            )
            .child(
                Label::new(format!("{}/{}", self.selected + 1, self.hits.len()))
                    .size(LabelSize::Small),
            )
            .child(div().flex_1())
            .when_some(
                self.hits
                    .get(self.selected)
                    .and_then(|hit| hit.qualified_name(self.session.source().engine)),
                |row, name| {
                    row.child(
                        IconButton::new("copy-qualified-hit", IconName::Copy)
                            .aria_label(t("Copy qualified name"))
                            .tooltip(Tooltip::text(t("Copy qualified name")))
                            .on_click(move |_, _, cx| {
                                cx.write_to_clipboard(gpui::ClipboardItem::new_string(name.clone()))
                            }),
                    )
                },
            )
            .child(
                IconButton::new("reveal-hit", IconName::Crosshair)
                    .aria_label(t("Reveal in database tree"))
                    .disabled(!active)
                    .tooltip(Tooltip::for_action_title(
                        if active {
                            t("Reveal in database tree")
                        } else {
                            t("This schema is outside the current tree")
                        },
                        &RevealSearchResult,
                    ))
                    .on_click(cx.listener(|search, _, window, cx| {
                        search.open(search.selected, true, false, window, cx)
                    })),
            )
            .child(
                IconButton::new("open-hit-tab", IconName::ArrowUpRight)
                    .aria_label(label)
                    .tooltip(Tooltip::for_action_title(label, &OpenSearchResultInNewTab))
                    .on_click(cx.listener(|search, _, window, cx| {
                        search.open(search.selected, false, true, window, cx)
                    })),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn duplicate_column_names_keep_each_qualified_path_and_noncurrent_schema_is_a_draft() {
        let hit = |schema: &str, active: &str| {
            Hit::parse(
                Engine::Postgres,
                [
                    "字段.1",
                    "COLUMN",
                    "store",
                    schema,
                    "order \"items\"",
                    active,
                ]
                .into_iter()
                .map(|value| Some(value.to_owned()))
                .collect(),
            )
            .expect("column")
        };
        let current = hit("public", "1");
        let other = hit("tenant.2", "0");
        assert_ne!(current, other);
        assert!(current.active && !other.active);
        assert_eq!(
            other.qualified_name(Engine::Postgres).as_deref(),
            Some(r#""tenant.2"."order ""items"""."字段.1""#)
        );
        assert!(
            other
                .qualified_draft()
                .starts_with(r#"SELECT "字段.1" FROM "tenant.2"."order ""items""" LIMIT "#)
        );
    }
}
