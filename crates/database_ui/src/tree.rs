mod databases;
mod navigation;
pub(super) use databases::Databases;
pub(super) use navigation::Navigation;

use super::*;
use gpui::{ClipboardItem, uniform_list};
use ui::{ContextMenu, ContextMenuEntry, ListItem, right_click_menu};

pub(super) enum Columns {
    Loading(Task<()>),
    Ready(Vec<(String, String)>),
    Failed(String),
}

#[derive(Clone, Copy)]
enum TreeRow {
    Object(usize),
    Field(usize, usize),
}

pub(super) fn admin_entry(
    panel: &Entity<DatabasePanel>,
    source: &Source,
    label: &'static str,
    icon: IconName,
    action: admin::Action,
) -> ContextMenuEntry {
    let panel = panel.clone();
    let mut source = source.clone();
    if action == admin::Action::CreateDatabase {
        source.database.clear();
    }
    let color = match action {
        admin::Action::DropDatabase | admin::Action::DropTable(_) => Color::Error,
        admin::Action::TruncateTable(_) => Color::Warning,
        _ => Color::Muted,
    };
    ContextMenuEntry::new(label)
        .icon(icon)
        .icon_color(color)
        .handler(move |window, cx| {
            admin::open(panel.clone(), source.clone(), action.clone(), window, cx)
        })
}

fn dump_menu(
    menu: ContextMenu,
    panel: &Entity<DatabasePanel>,
    source: &Source,
    table: Option<String>,
) -> ContextMenu {
    let (panel, source) = (panel.clone(), source.clone());
    menu.submenu_with_icon(
        t("Dump SQL file"),
        IconName::Download,
        move |mut menu, _, _| {
            for (label, data) in [
                (t("Structure and data"), true),
                (t("Structure only"), false),
            ] {
                let (panel, source, table) = (panel.clone(), source.clone(), table.clone());
                menu = menu.entry(label, None, move |window, cx| {
                    sql_file::dump(
                        panel.clone(),
                        source.clone(),
                        table.clone(),
                        data,
                        window,
                        cx,
                    )
                });
            }
            menu
        },
    )
}

fn table_actions(
    mut menu: ContextMenu,
    panel: &Entity<DatabasePanel>,
    source: &Source,
    table: &str,
    is_view: bool,
) -> ContextMenu {
    use admin::Action;
    let server = matches!(source.engine, Engine::Mysql | Engine::Mariadb)
        && !database_core::admin::is_system_database(&source.database);
    let writable = !source.production
        && !source.read_only
        && (!matches!(source.engine, Engine::Mysql | Engine::Mariadb) || server);
    let (preview, target, name) = (panel.clone(), source.clone(), table.to_owned());
    menu = menu.item(
        ContextMenuEntry::new(t("Preview table data"))
            .icon(IconName::Eye)
            .handler(move |window, cx| {
                console::preview_table(preview.clone(), target.clone(), name.clone(), window, cx)
            }),
    );
    if writable && !is_view {
        let (design, target, name) = (panel.clone(), source.clone(), table.to_owned());
        menu = menu.item(
            ContextMenuEntry::new(t("Design table…"))
                .icon(IconName::Pencil)
                .handler(move |window, cx| {
                    table_design::open(
                        design.clone(),
                        target.clone(),
                        name.clone(),
                        None,
                        window,
                        cx,
                    );
                }),
        );
    }
    if server && writable {
        menu = menu.item(admin_entry(
            panel,
            source,
            t("New table…"),
            IconName::Plus,
            Action::CreateTable,
        ));
        if !is_view {
            let (copy, target, name) = (panel.clone(), source.clone(), table.to_owned());
            menu = menu
                .item(admin_entry(
                    panel,
                    source,
                    t("Rename table…"),
                    IconName::Pencil,
                    Action::RenameTable(table.into()),
                ))
                .submenu_with_icon(t("Duplicate table"), IconName::Copy, move |menu, _, _| {
                    menu.item(admin_entry(
                        &copy,
                        &target,
                        t("Structure and data"),
                        IconName::Table,
                        Action::CopyTable(name.clone(), true),
                    ))
                    .item(admin_entry(
                        &copy,
                        &target,
                        t("Structure only"),
                        IconName::Code,
                        Action::CopyTable(name.clone(), false),
                    ))
                });
        }
    }
    menu = menu.separator();
    if writable && !is_view {
        let (import, target, name) = (panel.clone(), source.clone(), table.to_owned());
        menu = menu.item(
            ContextMenuEntry::new(t("Import wizard…"))
                .icon(IconName::FolderOpen)
                .handler(move |window, cx| {
                    schema::open_with_table(
                        import.clone(),
                        target.clone(),
                        schema::Mode::Import,
                        Some(name.clone()),
                        window,
                        cx,
                    )
                }),
        );
    }
    let (export, destination, name) = (panel.clone(), source.clone(), table.to_owned());
    menu = menu.item(
        ContextMenuEntry::new(t("Export wizard…"))
            .icon(IconName::Download)
            .handler(move |window, cx| {
                DatabasePanel::export_table(
                    export.clone(),
                    destination.clone(),
                    name.clone(),
                    window,
                    cx,
                )
            }),
    );
    if server && !is_view {
        menu = dump_menu(menu, panel, source, Some(table.into()));
    }
    let (refresh, target, name) = (panel.clone(), source.clone(), table.to_owned());
    menu = menu.separator().item(
        ContextMenuEntry::new(t("Refresh"))
            .icon(IconName::RotateCw)
            .handler(move |window, cx| {
                refresh.update(cx, |panel, cx| {
                    panel.invalidate_metadata(&target);
                    panel
                        .expanded
                        .remove(&(target.id, target.database.clone(), name.clone()));
                    panel.expand(&target, name.clone(), window, cx);
                })
            }),
    );
    menu
}

fn draft(
    panel: Entity<DatabasePanel>,
    source: Source,
    text: String,
    window: &mut Window,
    cx: &mut App,
) {
    console::open(panel, source, Operation::Query(text), None, window, cx)
}

fn query_action(
    panel: &Entity<DatabasePanel>,
    source: &Source,
    label: &'static str,
    text: String,
) -> ContextMenuEntry {
    let panel = panel.clone();
    let source = source.clone();
    ContextMenuEntry::new(label)
        .icon(IconName::Terminal)
        .handler(move |window, cx| {
            draft(panel.clone(), source.clone(), text.clone(), window, cx);
        })
}

pub(super) fn redis_read(key: &str, kind: &str) -> String {
    let key = serde_json::to_string(key).unwrap_or_default();
    match kind {
        "string" => format!("GET {key}"),
        "hash" => format!("HSCAN {key} 0 COUNT 100"),
        "list" => format!("LRANGE {key} 0 99"),
        "set" => format!("SSCAN {key} 0 COUNT 100"),
        "zset" => format!("ZRANGE {key} 0 99 WITHSCORES"),
        "stream" => format!("XRANGE {key} - + COUNT 100"),
        _ => format!("TYPE {key}"),
    }
}

fn tree_columns(page: Page) -> Vec<(String, String)> {
    let mut foreign = std::collections::HashSet::new();
    let mut primary_constraints = std::collections::HashSet::new();
    let mut keys = Vec::new();
    for row in &page.rows {
        let [Some(kind), Some(name), Some(detail), ..] = row.as_slice() else {
            continue;
        };
        match kind.as_str() {
            "foreign key" => {
                foreign.insert(name.clone());
            }
            "constraint" if detail.starts_with("PRIMARY KEY ") => {
                primary_constraints.insert(name.clone());
            }
            "unique key" => {
                if let Some((_, column)) = detail.split_once(':') {
                    keys.push((name.clone(), column.to_owned()));
                }
            }
            _ => {}
        }
    }
    let primary = keys
        .into_iter()
        .filter(|(key, _)| primary_constraints.contains(key))
        .map(|(_, column)| column)
        .collect::<std::collections::HashSet<_>>();
    let mut columns = console::column_definitions(page);
    for (name, description) in &mut columns {
        let end = description.find(" · ").unwrap_or(description.len());
        if foreign.contains(name) {
            description.insert_str(end, " FOREIGN KEY");
        }
        if primary.contains(name) {
            description.insert_str(end, " PRIMARY KEY");
        }
    }
    columns
}

impl DatabasePanel {
    fn expand(
        &mut self,
        source: &Source,
        table: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key = (source.id, source.database.clone(), table.clone());
        if matches!(
            self.expanded.remove(&key),
            Some(Columns::Ready(_) | Columns::Loading(_))
        ) {
            cx.notify();
            return;
        }
        let Ok((session, credential)) = self.tree_session(source) else {
            return;
        };
        let request = Self::execute(
            session.clone(),
            credential,
            None,
            Operation::Describe(table),
            Actor::User,
            false,
            window,
            cx,
        );
        let pending = cx.spawn({
            let key = key.clone();
            async move |panel, cx| {
                let result = request.await;
                panel
                    .update(cx, |panel, cx| {
                        if !session.active() || !panel.expanded.contains_key(&key) {
                            return;
                        }
                        let columns = match result {
                            Ok(page) if !page.truncated && page.next.is_none() => {
                                let columns = tree_columns(page);
                                if columns.is_empty() {
                                    Columns::Failed(t("Table metadata is incomplete").into())
                                } else {
                                    Columns::Ready(columns)
                                }
                            }
                            Ok(_) => Columns::Failed(t("Table metadata is incomplete").into()),
                            Err(error) => Columns::Failed(t(&error.to_string()).to_owned()),
                        };
                        panel.expanded.insert(key, columns);
                        cx.notify();
                    })
                    .log_err();
            }
        });
        self.expanded.insert(key, Columns::Loading(pending));
        cx.notify();
    }

    fn field_row(
        &self,
        source: &Source,
        table: &str,
        field: usize,
        index: usize,
        is_view: bool,
        cx: &Context<Self>,
    ) -> Option<AnyElement> {
        let columns = self
            .expanded
            .get(&(source.id, source.database.clone(), table.to_owned()))?;
        let table = table.to_owned();
        let source = source.clone();
        let values = match columns {
            Columns::Ready(columns) => columns.get(field)?,
            Columns::Loading(_task) => {
                return Some(
                    h_flex()
                        .pl_8()
                        .h(rems(1.75))
                        .child(ui::SpinnerLabel::new())
                        .into_any_element(),
                );
            }
            Columns::Failed(message) => {
                return Some(
                    h_flex()
                        .pl_8()
                        .h(rems(1.75))
                        .child(Button::new(("retry-columns", index), t("Retry")).on_click(
                            cx.listener(move |this, _, window, cx| {
                                this.expand(&source, table.clone(), window, cx)
                            }),
                        ))
                        .child(
                            Label::new(message.clone())
                                .size(LabelSize::Small)
                                .color(Color::Error)
                                .truncate(),
                        )
                        .into_any_element(),
                );
            }
        };
        let (name, kind) = values.clone();
        let (definition, comment) = kind.split_once(" · ").unwrap_or((&kind, ""));
        let primary = definition.contains(" PRIMARY KEY");
        let foreign = definition.contains(" FOREIGN KEY");
        let title = format!("{name}  {kind}");
        let display_type = definition
            .replace(" PRIMARY KEY", "")
            .replace(" FOREIGN KEY", "");
        let display_type = if comment.is_empty() {
            display_type
        } else {
            format!("{display_type} · {comment}")
        };
        let panel = cx.entity();
        let show = {
            let panel = panel.clone();
            let table = table.clone();
            let source = source.clone();
            let name = name.clone();
            move |window: &mut Window, cx: &mut App| {
                console::open_column(
                    panel.clone(),
                    source.clone(),
                    table.clone(),
                    name.clone(),
                    window,
                    cx,
                )
            }
        };
        let node = navigation::Node::new(&source, "COLUMN", &table, Some(name.clone()));
        let selected = self.navigation.selected(&node);
        let row = ListItem::new(("field", index))
            .height(rems(1.75))
            .indent_level(
                if matches!(source.engine, Engine::Mysql | Engine::Mariadb) {
                    4
                } else {
                    3
                },
            )
            .indent_step_size(px(14.))
            .start_slot(
                (if primary {
                    Icon::from_path("icons/database_primary_key.svg")
                } else if foreign {
                    Icon::new(IconName::Link)
                } else {
                    Icon::new(IconName::Code)
                })
                .size(IconSize::Small)
                .color(if primary || foreign {
                    Color::Accent
                } else {
                    Color::Muted
                }),
            )
            .child(
                self.navigation
                    .label(&name)
                    .single_line()
                    .truncate_middle()
                    .flex_1(),
            )
            .end_slot(
                div().max_w(rems(7.)).overflow_hidden().child(
                    Label::new(display_type)
                        .single_line()
                        .truncate()
                        .color(Color::Muted)
                        .size(LabelSize::XSmall),
                ),
            )
            .on_click({
                let show = show.clone();
                let panel = panel.clone();
                move |event, window, cx| {
                    panel.update(cx, |panel, cx| panel.choose_node(node.clone(), window, cx));
                    if event.click_count() == 2 {
                        show(window, cx)
                    }
                }
            });
        Some(
            right_click_menu(("field-menu", index))
                .trigger(move |active, _, _| {
                    row.toggle_state(active || selected)
                        .tooltip(Tooltip::text(title))
                })
                .menu(move |window, cx| {
                    ContextMenu::build(window, cx, |menu, _, _| {
                        let quote = if matches!(source.engine, Engine::Mysql | Engine::Mariadb) {
                            '`'
                        } else {
                            '"'
                        };
                        let quoted = |name: &str| {
                            format!(
                                "{quote}{}{quote}",
                                name.replace(quote, &format!("{quote}{quote}"))
                            )
                        };
                        let sql = format!(
                            "SELECT {} FROM {} LIMIT {}",
                            quoted(&name),
                            quoted(&table),
                            database_core::MAX_ROWS
                        );
                        menu.item(query_action(&panel, &source, t("New query"), sql))
                            .entry(t("View column definition"), None, show.clone())
                            .when(
                                !is_view && !source.production && !source.read_only,
                                |menu| {
                                    let (panel, source, table, name) = (
                                        panel.clone(),
                                        source.clone(),
                                        table.clone(),
                                        name.clone(),
                                    );
                                    menu.entry(t("Modify table…"), None, move |window, cx| {
                                        table_design::open(
                                            panel.clone(),
                                            source.clone(),
                                            table.clone(),
                                            Some(name.clone()),
                                            window,
                                            cx,
                                        )
                                    })
                                },
                            )
                            .separator()
                            .entry(t("Copy name"), None, {
                                let name = name.clone();
                                move |_, cx| {
                                    cx.write_to_clipboard(ClipboardItem::new_string(name.clone()))
                                }
                            })
                    })
                })
                .into_any_element(),
        )
    }

    fn object_rows(&self, connection: &Connection) -> Vec<TreeRow> {
        let source = connection.session.source();
        let mut rows = Vec::new();
        for (index, row) in connection.page.rows.iter().enumerate() {
            rows.push(TreeRow::Object(index));
            if let Some(Some(name)) = row.first()
                && let Some(fields) =
                    self.expanded
                        .get(&(source.id, source.database.clone(), name.clone()))
            {
                let count = match fields {
                    Columns::Ready(columns) => columns.len(),
                    _ => 1,
                };
                rows.extend((0..count).map(|field| TreeRow::Field(index, field)));
            }
        }
        rows
    }

    fn render_object(
        &self,
        connection: &Connection,
        row: TreeRow,
        index: usize,
        cx: &Context<Self>,
    ) -> Option<AnyElement> {
        let source = connection.session.source();
        let object = match row {
            TreeRow::Object(object) | TreeRow::Field(object, _) => object,
        };
        let values = connection.page.rows.get(object)?;
        let name = values.first()?.as_ref()?;
        match row {
            TreeRow::Object(_) => object_row(
                &self.navigation,
                cx.entity(),
                source,
                index,
                values,
                self.expanded
                    .contains_key(&(source.id, source.database.clone(), name.clone())),
            ),
            TreeRow::Field(_, field) => self.field_row(
                source,
                name,
                field,
                index,
                values
                    .get(1)
                    .and_then(Option::as_deref)
                    .is_some_and(|kind| kind.eq_ignore_ascii_case("view")),
                cx,
            ),
        }
    }

    pub(super) fn objects(
        &self,
        source: &Source,
        connection: &Connection,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let rows = self.object_rows(connection);
        let count = rows.len();
        let next = connection.page.next;
        let target = source.clone();
        let revision = connection.revision;
        let mut tree = v_flex().w_full().flex_1().min_h(rems(3.5));
        if count == 0 {
            tree = tree.child(
                div().pl_6().py_1().child(
                    Label::new(if next.is_some() {
                        t("No matches on this page")
                    } else {
                        t("No matching objects")
                    })
                    .color(Color::Muted)
                    .size(LabelSize::Small),
                ),
            );
        } else {
            tree = tree.child(
                uniform_list(
                    SharedString::from(format!("objects-{revision}")),
                    count,
                    cx.processor(move |this, range: std::ops::Range<usize>, _, cx| {
                        let Some(current) = this
                            .connections
                            .get(&target.id)
                            .filter(|current| current.revision == revision)
                        else {
                            return Vec::new();
                        };
                        range
                            .filter_map(|index| {
                                this.render_object(current, *rows.get(index)?, index, cx)
                            })
                            .collect()
                    }),
                )
                .track_scroll(&self.navigation.scroll)
                .flex_1()
                .min_h_0()
                .w_full(),
            );
        }
        if connection.page.truncated {
            tree = tree.child(
                div().pl_6().child(
                    Label::new(t("Object list truncated"))
                        .color(Color::Warning)
                        .size(LabelSize::Small),
                ),
            );
        }
        let pages = self.page_controls(connection, cx);
        let height = rems(
            1.75 * (count.max(1)
                + usize::from(pages.is_some())
                + usize::from(connection.page.truncated)) as f32,
        );
        tree.max_h(height).children(pages)
    }

    fn page_controls(
        &self,
        connection: &Connection,
        cx: &Context<Self>,
    ) -> Option<impl IntoElement> {
        let source = connection.session.source();
        let (previous, loading) = self.page_state(source);
        let next = connection.page.next;
        if previous.is_none() && next.is_none() && connection.filter.is_empty() {
            return None;
        }
        let mut pages = h_flex()
            .id(SharedString::from(format!(
                "catalog-pages-{}",
                connection.session.id
            )))
            .h(rems(1.75))
            .pl_4()
            .gap_1();
        if !connection.filter.is_empty() {
            let source = source.clone();
            pages = pages.child(
                Button::new("clear-catalog-filter", t("Clear filter"))
                    .start_icon(Icon::new(IconName::Close).size(IconSize::Small))
                    .label_size(LabelSize::Small)
                    .disabled(loading)
                    .on_click(cx.listener(move |panel, _, window, cx| {
                        panel.change_catalog_page(&source, String::new(), 0, window, cx);
                    })),
            );
            if previous.is_none() && next.is_none() {
                return Some(pages);
            }
        }
        for (id, label, cursor, icon) in [
            ("back", t("Previous page"), previous, IconName::ChevronLeft),
            ("forward", t("Next page"), next, IconName::ChevronRight),
        ] {
            let source = source.clone();
            let filter = connection.filter.clone();
            pages = pages.child(
                Button::new(id, label)
                    .start_icon(Icon::new(icon).size(IconSize::Small))
                    .label_size(LabelSize::Small)
                    .disabled(cursor.is_none() || loading)
                    .on_click(cx.listener(move |this, _, window, cx| {
                        if let Some(cursor) = cursor {
                            this.change_catalog_page(&source, filter.clone(), cursor, window, cx);
                        }
                    })),
            );
        }
        Some(pages)
    }
}

fn object_row(
    navigation: &Navigation,
    panel: Entity<DatabasePanel>,
    source: &Source,
    index: usize,
    values: &[Option<String>],
    expanded: bool,
) -> Option<AnyElement> {
    let name = values.first()?.as_ref()?;
    let kind = values.get(1).and_then(Option::as_deref).unwrap_or_default();
    let extra = values.get(2).and_then(Option::as_deref);
    let (icon, badge, color) = match source.engine {
        Engine::Redis => {
            let label = match extra {
                Some("-1") | None => kind.to_owned(),
                Some(ttl) => format!("{kind} · {ttl}s"),
            };
            let icon = match kind {
                "hash" => IconName::Hash,
                "string" => IconName::Quote,
                "stream" => IconName::BoltOutlined,
                "list" => IconName::ListTree,
                _ => IconName::Table,
            };
            (icon, label, Color::Muted)
        }
        Engine::Elasticsearch => {
            let color = match extra {
                Some("green") => Color::Success,
                Some("yellow") => Color::Warning,
                Some("red") => Color::Error,
                _ => Color::Muted,
            };
            let status = extra.unwrap_or(kind);
            let label = match values.get(4).and_then(Option::as_deref) {
                Some(count) => format!("{count} · {status}"),
                None => status.to_owned(),
            };
            (IconName::ListTree, label, color)
        }
        _ if kind.eq_ignore_ascii_case("view") => {
            (IconName::Eye, t("View").to_owned(), Color::Muted)
        }
        _ => (IconName::Table, String::new(), Color::Muted),
    };
    let is_view = kind.eq_ignore_ascii_case("view");
    let kind = kind.to_owned();
    let source = source.clone();
    let name = name.clone();
    let redis_key = (source.engine == Engine::Redis && !source.production && !source.read_only)
        .then(|| serde_json::to_string(&name).ok())
        .flatten();
    let label: SharedString = name.clone().into();
    let browse = {
        let panel = panel.clone();
        let source = source.clone();
        let name = name.clone();
        move |window: &mut Window, cx: &mut App| {
            console::open(
                panel.clone(),
                source.clone(),
                Operation::Browse {
                    object: name.clone(),
                    offset: 0,
                },
                None,
                window,
                cx,
            );
        }
    };
    let node = navigation::Node::new(&source, &kind, &name, None);
    let selected = navigation.selected(&node);
    let item = ListItem::new(("database-object", index))
        .height(rems(1.75))
        .indent_level(match source.engine {
            Engine::Mysql | Engine::Mariadb => 3,
            _ if source.engine.is_sql() => 2,
            _ => 1,
        })
        .indent_step_size(px(14.))
        .when(source.engine.is_sql(), |row| {
            let (panel, source, name) = (panel.clone(), source.clone(), name.clone());
            let node = node.clone();
            row.toggle(expanded)
                .always_show_disclosure_icon(true)
                .on_toggle(move |_, window, cx| {
                    cx.stop_propagation();
                    panel.update(cx, |this, cx| {
                        this.choose_node(node.clone(), window, cx);
                        this.expand(&source, name.clone(), window, cx)
                    });
                })
        })
        .aria_role(gpui::Role::Button)
        .aria_label(label.clone())
        .start_slot(Icon::new(icon).size(IconSize::Small).color(Color::Muted))
        .child(
            h_flex().flex_1().min_w_0().pr_2().child(
                navigation
                    .label(&name)
                    .single_line()
                    .truncate_middle()
                    .flex_1(),
            ),
        )
        .when(!badge.is_empty(), |item| {
            item.end_slot(
                Label::new(badge)
                    .size(LabelSize::Small)
                    .color(color)
                    .single_line(),
            )
        })
        .on_click({
            let (panel, source, name, browse) =
                (panel.clone(), source.clone(), name.clone(), browse.clone());
            move |event, window, cx| {
                panel.update(cx, |panel, cx| panel.choose_node(node.clone(), window, cx));
                if event.click_count() == 2 {
                    if source.engine == Engine::Elasticsearch {
                        elastic_view::open(panel.clone(), source.clone(), name.clone(), window, cx);
                    } else {
                        browse(window, cx);
                    }
                }
            }
        });
    Some(
        right_click_menu(("object-menu", index))
            .trigger(move |active, _, _| {
                item.toggle_state(active || selected)
                    .tooltip(Tooltip::text(label))
            })
            .menu(move |window, cx| {
                let shareable = !source.production && panel.read(cx).session(&source).is_ok();
                ContextMenu::build(window, cx, |menu, _, _| {
                    let describe = Operation::Describe(name.clone());
                    let template = match source.engine {
                        Engine::Redis => redis_read(&name, &kind),
                        _ => console::initial_text(source.engine, &describe),
                    };
                    let label = match source.engine {
                        Engine::Redis => t("New command"),
                        Engine::Elasticsearch => t("New search"),
                        _ => t("New query"),
                    };
                    let open = ContextMenuEntry::new(if source.engine.is_sql() && !is_view {
                        t("Open table")
                    } else {
                        t("Browse data")
                    })
                    .icon(IconName::Table)
                    .handler(browse.clone());
                    let query = query_action(&panel, &source, label, template);
                    let menu = if source.engine.is_sql() {
                        let (panel, source, object) = (panel.clone(), source.clone(), name.clone());
                        menu.item(open)
                            .item(
                                ContextMenuEntry::new(t("Open in new tab"))
                                    .icon(IconName::ArrowUpRight)
                                    .handler(move |window, cx| {
                                        console::open_new(
                                            panel.clone(),
                                            source.clone(),
                                            Operation::Browse {
                                                object: object.clone(),
                                                offset: 0,
                                            },
                                            None,
                                            window,
                                            cx,
                                        )
                                    }),
                            )
                            .item(query)
                    } else {
                        let (panel, source, name) = (panel.clone(), source.clone(), name.clone());
                        let inspect = if source.engine == Engine::Redis {
                            t("Manage key…")
                        } else {
                            t("Explore documents")
                        };
                        menu.item(
                            ContextMenuEntry::new(inspect)
                                .icon(IconName::ListTree)
                                .handler(move |window, cx| {
                                    if source.engine == Engine::Redis {
                                        redis_key::open(
                                            panel.clone(),
                                            source.clone(),
                                            name.clone(),
                                            window,
                                            cx,
                                        );
                                    } else {
                                        elastic_view::open(
                                            panel.clone(),
                                            source.clone(),
                                            name.clone(),
                                            window,
                                            cx,
                                        );
                                    }
                                }),
                        )
                        .item(query)
                        .item(open)
                    };
                    let details = match source.engine {
                        Engine::Redis => t("Key details"),
                        Engine::Elasticsearch => t("View mapping"),
                        _ => t("View structure"),
                    };
                    menu.item(
                        ContextMenuEntry::new(details)
                            .icon(IconName::Info)
                            .handler({
                                let panel = panel.clone();
                                let source = source.clone();
                                let describe = describe.clone();
                                move |window, cx| {
                                    console::open(
                                        panel.clone(),
                                        source.clone(),
                                        describe.clone(),
                                        None,
                                        window,
                                        cx,
                                    )
                                }
                            }),
                    )
                    .when(source.engine.is_sql(), |menu| {
                        table_actions(menu, &panel, &source, &name, is_view)
                    })
                    .when(source.engine == Engine::Elasticsearch, |menu| {
                        menu.item(query_action(
                            &panel,
                            &source,
                            t("View aliases"),
                            format!("GET /{name}/_alias"),
                        ))
                        .when(
                            !source.production && !source.read_only,
                            |menu| {
                                menu.item(query_action(
                                    &panel,
                                    &source,
                                    t("New document…"),
                                    format!("PUT /{name}/_doc/\n{{\n  \"field\": \"value\"\n}}"),
                                ))
                            },
                        )
                    })
                    .when(source.engine == Engine::Redis, |menu| {
                        let key = serde_json::to_string(&name).unwrap_or_default();
                        menu.item(query_action(
                            &panel,
                            &source,
                            t("Check TTL"),
                            format!("TTL {key}"),
                        ))
                    })
                    .when_some(redis_key.as_ref(), |menu, key| {
                        let mut menu = menu.separator();
                        let edit = match kind.as_str() {
                            "string" => Some(format!("SET {key} ")),
                            "hash" => Some(format!("HSET {key} ")),
                            "list" => Some(format!("RPUSH {key} ")),
                            "set" => Some(format!("SADD {key} ")),
                            "zset" => Some(format!("ZADD {key} ")),
                            "stream" => Some(format!("XADD {key} * ")),
                            _ => None,
                        };
                        if let Some(text) = edit {
                            menu =
                                menu.item(query_action(&panel, &source, t("Write value…"), text));
                        }
                        for (label, text) in [
                            (t("Set expiration…"), format!("EXPIRE {key} 3600")),
                            (t("Remove expiration…"), format!("PERSIST {key}")),
                            (t("Rename key…"), format!("RENAMENX {key} ")),
                            (t("Delete key…"), format!("DEL {key}")),
                        ] {
                            let panel = panel.clone();
                            let source = source.clone();
                            menu = menu.entry(label, None, move |window, cx| {
                                console::open(
                                    panel.clone(),
                                    source.clone(),
                                    Operation::Query(text.clone()),
                                    None,
                                    window,
                                    cx,
                                );
                            });
                        }
                        menu
                    })
                    .separator()
                    .item(
                        ContextMenuEntry::new(t("Copy name"))
                            .icon(IconName::Copy)
                            .handler({
                                let name = name.clone();
                                move |_, cx| {
                                    cx.write_to_clipboard(ClipboardItem::new_string(name.clone()))
                                }
                            }),
                    )
                    .when_some(qualified_name(&source, &name), |menu, qualified| {
                        menu.item(
                            ContextMenuEntry::new(t("Copy qualified name"))
                                .icon(IconName::Code)
                                .handler(move |_, cx| {
                                    cx.write_to_clipboard(ClipboardItem::new_string(
                                        qualified.clone(),
                                    ));
                                }),
                        )
                    })
                    .when(shareable, |menu| {
                        let (panel, source, name) = (panel.clone(), source.clone(), name.clone());
                        menu.submenu_with_icon(t("Agent"), IconName::Sparkle, move |menu, _, _| {
                            menu.entry(t("Add object to Agent"), None, {
                                let (panel, source, describe) =
                                    (panel.clone(), source.clone(), describe.clone());
                                move |window, cx| {
                                    DatabasePanel::attach(
                                        panel.clone(),
                                        &source,
                                        &describe,
                                        None,
                                        window,
                                        cx,
                                    )
                                }
                            })
                            .when(source.engine.is_sql(), |menu| {
                                let (panel, source, name) =
                                    (panel.clone(), source.clone(), name.clone());
                                menu.entry(
                                    t("Preview schema for external Agent"),
                                    None,
                                    move |window, cx| {
                                        external::preview(
                                            panel.clone(),
                                            source.clone(),
                                            name.clone(),
                                            window,
                                            cx,
                                        )
                                    },
                                )
                            })
                        })
                    })
                    .when(
                        matches!(source.engine, Engine::Mysql | Engine::Mariadb)
                            && !is_view
                            && !source.production
                            && !source.read_only
                            && !database_core::admin::is_system_database(&source.database),
                        |menu| {
                            menu.separator()
                                .item(admin_entry(
                                    &panel,
                                    &source,
                                    t("Truncate table…"),
                                    IconName::Eraser,
                                    admin::Action::TruncateTable(name.clone()),
                                ))
                                .item(admin_entry(
                                    &panel,
                                    &source,
                                    t("Delete table…"),
                                    IconName::Trash,
                                    admin::Action::DropTable(name.clone()),
                                ))
                        },
                    )
                })
            })
            .into_any_element(),
    )
}

fn qualified_name(source: &Source, name: &str) -> Option<String> {
    match source.engine {
        Engine::Sqlite => Some(format!("main.\"{}\"", name.replace('"', "\"\""))),
        Engine::Mysql | Engine::Mariadb => Some(format!(
            "`{}`.`{}`",
            source.database.replace('`', "``"),
            name.replace('`', "``")
        )),
        _ => None,
    }
}

pub(super) enum Routines {
    Loading(Task<()>),
    Ready(Page),
    Failed(String),
}

impl DatabasePanel {
    pub(super) fn clear_children(&mut self, source: &Source) {
        self.expanded
            .retain(|(id, database, _), _| *id != source.id || database != &source.database);
        self.routines.remove(&(source.id, source.database.clone()));
    }

    fn toggle_routines(&mut self, source: &Source, window: &mut Window, cx: &mut Context<Self>) {
        let key = (source.id, source.database.clone());
        if matches!(
            self.routines.remove(&key),
            Some(Routines::Loading(_) | Routines::Ready(_))
        ) {
            cx.notify();
            return;
        }
        let Ok((session, credential)) = self.tree_session(source) else {
            return;
        };
        let request = Self::execute(
            session.clone(),
            credential,
            None,
            Operation::Routines,
            Actor::User,
            false,
            window,
            cx,
        );
        let task = cx.spawn({
            let key = key.clone();
            async move |panel, cx| {
                let result = request.await;
                panel
                    .update(cx, |panel, cx| {
                        if !session.active()
                            || !matches!(panel.routines.get(&key), Some(Routines::Loading(_)))
                        {
                            return;
                        }
                        let state = match result {
                            Ok(page) => Routines::Ready(page),
                            Err(error) => Routines::Failed(t(&error.to_string()).to_owned()),
                        };
                        panel.routines.insert(key, state);
                        cx.notify();
                    })
                    .log_err();
            }
        });
        self.routines.insert(key, Routines::Loading(task));
        cx.notify();
    }

    fn routine_header(&self, source: &Source, index: usize, cx: &Context<Self>) -> AnyElement {
        let state = self.routines.get(&(source.id, source.database.clone()));
        let expanded = state.is_some();
        let toggle = || {
            let target = source.clone();
            cx.listener(move |panel, _: &gpui::ClickEvent, window, cx| {
                cx.stop_propagation();
                panel.toggle_routines(&target, window, cx);
            })
        };
        ListItem::new(("routines", index))
            .height(rems(1.75))
            .indent_level(if source.engine == Engine::Postgres {
                1
            } else {
                2
            })
            .indent_step_size(px(14.))
            .toggle(expanded)
            .always_show_disclosure_icon(true)
            .on_toggle(toggle())
            .on_click(toggle())
            .start_slot(
                Icon::new(IconName::Code)
                    .size(IconSize::Small)
                    .color(Color::Muted),
            )
            .child(
                Label::new(t("Procedures and functions"))
                    .size(LabelSize::Small)
                    .single_line()
                    .truncate(),
            )
            .when_some(state, |row, state| match state {
                Routines::Loading(_task) => row.end_slot(ui::SpinnerLabel::new()),
                Routines::Ready(page) => row.end_slot(
                    Label::new(format!(
                        "{}{}",
                        page.rows.len(),
                        if page.truncated { "+" } else { "" }
                    ))
                    .size(LabelSize::XSmall)
                    .color(Color::Muted),
                ),
                Routines::Failed(error) => row
                    .end_slot(
                        Label::new(t("Retry"))
                            .size(LabelSize::Small)
                            .color(Color::Error),
                    )
                    .tooltip(Tooltip::text(error.clone())),
            })
            .into_any_element()
    }

    pub(super) fn routine_list(&self, source: &Source, cx: &mut Context<Self>) -> impl IntoElement {
        let mut tree = v_flex()
            .flex_none()
            .child(self.routine_header(source, 0, cx));
        if let Some(Routines::Ready(page)) =
            self.routines.get(&(source.id, source.database.clone()))
        {
            if page.rows.is_empty() {
                tree = tree.child(
                    Label::new(t("No matching objects"))
                        .color(Color::Muted)
                        .size(LabelSize::Small),
                );
            }
            for (index, row) in page.rows.iter().enumerate() {
                if let Some(row) = routine_row(&self.navigation, cx.entity(), source, index, row) {
                    tree = tree.child(row);
                }
            }
            if page.truncated {
                tree = tree.child(Label::new(t("Object list truncated")).color(Color::Warning));
            }
        }
        tree
    }
}

fn routine_row(
    navigation: &Navigation,
    panel: Entity<DatabasePanel>,
    source: &Source,
    index: usize,
    row: &[Option<String>],
) -> Option<AnyElement> {
    let name = row.first()?.clone()?;
    let source = source.clone();

    let kind = row.get(1).and_then(Clone::clone).unwrap_or_default();
    let show = {
        let (panel, source, name) = (panel.clone(), source.clone(), name.clone());
        let kind = kind.clone();
        move |window: &mut Window, cx: &mut App| {
            console::open_routine(
                panel.clone(),
                source.clone(),
                name.clone(),
                kind.clone(),
                window,
                cx,
            )
        }
    };
    let label = if kind.eq_ignore_ascii_case("function") {
        t("Function")
    } else {
        t("Procedure")
    };
    let node = navigation::Node::new(&source, &kind, &name, None);
    let selected = navigation.selected(&node);
    let row = ListItem::new(("routine", index))
        .indent_level(if source.engine == Engine::Postgres {
            1
        } else {
            3
        })
        .indent_step_size(px(14.))
        .height(rems(1.75))
        .start_slot(
            Icon::new(IconName::Code)
                .size(IconSize::Small)
                .color(Color::Accent),
        )
        .child(navigation.label(&name).truncate())
        .end_slot(
            Label::new(label)
                .color(Color::Muted)
                .size(LabelSize::XSmall),
        )
        .on_click({
            let show = show.clone();
            let panel = panel.clone();
            move |event, window, cx| {
                panel.update(cx, |panel, cx| panel.choose_node(node.clone(), window, cx));
                if event.click_count() == 2 {
                    show(window, cx)
                }
            }
        });
    Some(
        right_click_menu(("routine-menu", index))
            .trigger(move |active, _, _| row.toggle_state(active || selected))
            .menu(move |window, cx| {
                ContextMenu::build(window, cx, |menu, _, _| {
                    menu.entry(t("View definition"), None, show.clone())
                        .when(!source.production && !source.read_only, |menu| {
                            let (panel, source, name, kind) =
                                (panel.clone(), source.clone(), name.clone(), kind.clone());
                            menu.item(
                                ContextMenuEntry::new(if kind.eq_ignore_ascii_case("function") {
                                    t("Run function…")
                                } else {
                                    t("Run procedure…")
                                })
                                .icon(IconName::PlayFilled)
                                .handler(move |window, cx| {
                                    routine::open(
                                        panel.clone(),
                                        source.clone(),
                                        name.clone(),
                                        kind.clone(),
                                        window,
                                        cx,
                                    )
                                }),
                            )
                        })
                        .separator()
                        .entry(t("Copy name"), None, {
                            let name = name.clone();
                            move |_, cx| {
                                cx.write_to_clipboard(ClipboardItem::new_string(name.clone()))
                            }
                        })
                })
            })
            .into_any_element(),
    )
}

#[cfg(test)]
pub(super) async fn test_inline(
    panel: &Entity<DatabasePanel>,
    source: &Source,
    cx: &mut gpui::VisualTestContext,
) {
    let mut other = source.clone();
    other.database = "luma_secondary".into();
    let root = panel.read_with(cx, |panel, _| {
        panel.connections.get(&source.id).expect("root").session.id
    });
    panel
        .update_in(cx, |panel, window, cx| {
            panel.toggle_database(other.clone(), window, cx);
            panel.take_branch_task(&other).expect("parallel database")
        })
        .await;
    let target = crate::tests::test_target(panel, cx);
    panel.update_in(cx, |panel, window, cx| {
        panel.review_access(other.clone(), target.clone(), window, cx);
        panel.select_branch(source.id, Some(source.database.clone()));
        panel.select_branch(source.id, Some(other.database.clone()));
    });
    cx.simulate_prompt_answer("Include data");
    cx.run_until_parked();
    panel.read_with(cx, |state, _| {
        assert!(state.share_for(&other, target.thread_id()).is_none());
        assert_eq!(
            state.session(&other).expect("branch").0.grant(),
            Grant::None
        )
    });
    let key = |target: &Source| {
        (
            target.id,
            target.database.clone(),
            "target_probe".to_owned(),
        )
    };
    panel.update_in(cx, |panel, window, cx| {
        for target in [source, &other] {
            let connection = panel.tree_connection(target).expect("open branch");
            assert!(
                connection
                    .page
                    .rows
                    .iter()
                    .any(|row| row.first().and_then(Option::as_deref) == Some("target_probe"))
            );
            panel.expand(target, "target_probe".into(), window, cx);
            panel.toggle_routines(target, window, cx);
        }
    });
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(12);
    loop {
        cx.run_until_parked();
        if panel.read_with(cx, |panel, _| {
            [source, &other].iter().all(|target| {
                matches!(panel.expanded.get(&key(target)), Some(Columns::Ready(_)))
                    && matches!(
                        panel.routines.get(&(target.id, target.database.clone())),
                        Some(Routines::Ready(_))
                    )
            })
        }) {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "both database branches must finish"
        );
        std::thread::yield_now();
    }
    panel
        .update_in(cx, |panel, window, cx| {
            for (target, field) in [(source, "primary_field"), (&other, "secondary_field")] {
                let Some(Columns::Ready(fields)) = panel.expanded.get(&key(target)) else {
                    panic!("column list missing")
                };
                assert!(fields.iter().any(|(name, _)| name == field));
            }
            panel.refresh_database(&other, window, cx);
            panel
                .take_branch_task(&other)
                .expect("single database refresh")
        })
        .await;
    panel.update_in(cx, |panel, window, cx| {
        assert!(panel.expanded.contains_key(&key(source)));
        assert!(!panel.expanded.contains_key(&key(&other)));
        panel.toggle_database(other.clone(), window, cx);
        assert!(panel.tree_connection(&other).is_none());
        assert!(panel.expanded.contains_key(&key(source)));
        assert_eq!(
            panel
                .connections
                .get(&source.id)
                .expect("root stays")
                .session
                .id,
            root
        );
        panel.select_branch(source.id, Some(source.database.clone()));
    });
}
