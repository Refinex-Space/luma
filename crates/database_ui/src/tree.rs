use super::*;
use gpui::{ClipboardItem, uniform_list};
use ui::{ContextMenu, ListItem, right_click_menu};

impl DatabasePanel {
    pub(super) fn objects(
        &self,
        source: &Source,
        connection: &Connection,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let count = connection.page.rows.len();
        let source = source.clone();
        let filter = connection.filter.clone();
        let list_source = source.clone();
        v_flex()
            .w_full()
            .flex_none()
            .when(count == 0, |tree| {
                tree.child(
                    div().pl_6().py_1().child(
                        Label::new(if connection.page.next.is_some() {
                            t("No matches on this page")
                        } else {
                            t("No matching objects")
                        })
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                    ),
                )
            })
            .when(count != 0, |tree| {
                tree.child(
                    uniform_list(
                        SharedString::from(format!("objects-{}", source.id)),
                        count,
                        cx.processor(move |this, range: std::ops::Range<usize>, _, cx| {
                            let Some(current) = this.connections.get(&list_source.id) else {
                                return Vec::new();
                            };
                            if current.session.source() != &list_source {
                                return Vec::new();
                            }
                            range
                                .filter_map(|index| {
                                    let values = current.page.rows.get(index)?;
                                    object_row(cx.entity(), &list_source, index, values)
                                })
                                .collect()
                        }),
                    )
                    .h(rems(1.75 * count.min(16) as f32))
                    .w_full(),
                )
            })
            .when(connection.page.truncated, |tree| {
                tree.child(
                    div().pl_6().child(
                        Label::new(t("Object list truncated"))
                            .color(Color::Warning)
                            .size(LabelSize::Small),
                    ),
                )
            })
            .when_some(connection.page.next, |tree, cursor| {
                tree.child(
                    h_flex().pl_5().child(
                        Button::new(
                            SharedString::from(format!("next-{}", source.id)),
                            t("Next page"),
                        )
                        .end_icon(Icon::new(IconName::ChevronRight).size(IconSize::Small))
                        .on_click(cx.listener(
                            move |this, _, window, cx| {
                                this.connect(source.clone(), filter.clone(), cursor, window, cx);
                            },
                        )),
                    ),
                )
            })
    }
}

fn object_row(
    panel: Entity<DatabasePanel>,
    source: &Source,
    index: usize,
    values: &[Option<String>],
) -> Option<AnyElement> {
    let name = values.first()?.as_ref()?;
    if source.lists_databases() {
        let name = name.clone();
        let source = source.clone();
        return Some(
            ListItem::new(("database-name", index))
                .height(rems(1.75))
                .indent_level(1)
                .indent_step_size(px(16.))
                .aria_role(gpui::Role::Button)
                .aria_label(SharedString::from(name.clone()))
                .start_slot(
                    Icon::new(IconName::Database)
                        .size(IconSize::Small)
                        .color(Color::Muted),
                )
                .child(Label::new(name.clone()).single_line().truncate())
                .end_slot(
                    Icon::new(IconName::ChevronRight)
                        .size(IconSize::Small)
                        .color(Color::Muted),
                )
                .on_click(move |_, window, cx| {
                    panel.update(cx, |panel, cx| {
                        panel.switch_database(&source, name.clone(), window, cx)
                    });
                })
                .into_any_element(),
        );
    }
    let kind = values.get(1).and_then(Option::as_deref).unwrap_or_default();
    let extra = values.get(2).and_then(Option::as_deref);
    let (icon, badge, color) = match source.engine {
        Engine::Redis => {
            let label = match extra {
                Some("-1") | None => kind.to_owned(),
                Some(ttl) => format!("{kind} · {ttl}s"),
            };
            (IconName::Hash, label, Color::Muted)
        }
        Engine::Elasticsearch => {
            let color = match extra {
                Some("green") => Color::Success,
                Some("yellow") => Color::Warning,
                Some("red") => Color::Error,
                _ => Color::Muted,
            };
            (IconName::ListTree, extra.unwrap_or(kind).to_owned(), color)
        }
        _ if kind.eq_ignore_ascii_case("view") => {
            (IconName::Eye, t("View").to_owned(), Color::Muted)
        }
        _ => (IconName::Table, String::new(), Color::Muted),
    };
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
    let item = ListItem::new(("database-object", index))
        .height(rems(1.75))
        .indent_level(1)
        .indent_step_size(px(16.))
        .aria_role(gpui::Role::Button)
        .aria_label(label.clone())
        .start_slot(Icon::new(icon).size(IconSize::Small).color(Color::Muted))
        .child(Label::new(label.clone()).single_line().truncate())
        .when(!badge.is_empty(), |item| {
            item.end_slot(
                Label::new(badge)
                    .size(LabelSize::Small)
                    .color(color)
                    .single_line(),
            )
        })
        .on_click({
            let browse = browse.clone();
            move |event, window, cx| {
                if event.click_count() < 2 {
                    browse(window, cx);
                }
            }
        });
    Some(
        right_click_menu(("object-menu", index))
            .trigger(move |active, _, _| item.toggle_state(active).tooltip(Tooltip::text(label)))
            .menu(move |window, cx| {
                ContextMenu::build(window, cx, |menu, _, _| {
                    let describe = Operation::Describe(name.clone());
                    menu.entry(t("Browse data"), None, browse.clone())
                        .entry(t("Describe object"), None, {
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
                        })
                        .when_some(redis_key.as_ref(), |menu, key| {
                            let mut menu = menu.separator();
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
                        .entry(t("Copy name"), None, {
                            let name = name.clone();
                            move |_, cx| {
                                cx.write_to_clipboard(ClipboardItem::new_string(name.clone()))
                            }
                        })
                        .when_some(qualified_name(&source, &name), |menu, qualified| {
                            menu.entry(t("Copy qualified name"), None, move |_, cx| {
                                cx.write_to_clipboard(ClipboardItem::new_string(qualified.clone()));
                            })
                        })
                        .when(!source.production && source.engine.is_sql(), |menu| {
                            let panel = panel.clone();
                            let source = source.clone();
                            let name = name.clone();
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
                        .when(!source.production, |menu| {
                            menu.entry(t("Add object to Agent"), None, {
                                let panel = panel.clone();
                                let source = source.clone();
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
                        })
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

impl DatabasePanel {
    pub(super) fn routine_list(&self, source: &Source, cx: &mut Context<Self>) -> impl IntoElement {
        let id = source.id;
        let target = source.clone();
        let page = self.routines.get(&id);
        let mut tree = v_flex().pl_2().flex_none().gap_0p5().child(
            h_flex()
                .id("routines")
                .cursor_pointer()
                .rounded_sm()
                .h_7()
                .gap_1()
                .hover(|row| row.bg(cx.theme().colors().element_hover))
                .child(
                    Icon::new(if page.is_some() {
                        IconName::ChevronDown
                    } else {
                        IconName::ChevronRight
                    })
                    .size(IconSize::Small),
                )
                .child(
                    Icon::new(IconName::Code)
                        .size(IconSize::Small)
                        .color(Color::Muted),
                )
                .child(Label::new(t("Procedures and functions")).size(LabelSize::Small))
                .on_click(cx.listener(move |panel, _, window, cx| {
                    if panel.routines.remove(&id).is_some() {
                        cx.notify();
                        return;
                    }
                    let Some(connection) = panel.connections.get(&id) else {
                        return;
                    };
                    let revision = connection.revision;
                    let request = Self::execute(
                        connection.session.clone(),
                        panel
                            .sources
                            .iter()
                            .any(|saved| saved.source.id == id && saved.credential),
                        None,
                        Operation::Routines,
                        Actor::User,
                        false,
                        window,
                        cx,
                    );
                    panel.routine_job = Some(cx.spawn(async move |panel, cx| {
                        let result = request.await;
                        panel
                            .update(cx, |panel, cx| {
                                if panel
                                    .connections
                                    .get(&id)
                                    .is_some_and(|c| c.revision == revision)
                                {
                                    match result {
                                        Ok(page) => {
                                            panel.routines.insert(id, page);
                                            panel.status = None;
                                        }
                                        Err(error) => panel.error(t(&error.to_string())),
                                    }
                                }
                                panel.routine_job = None;
                                cx.notify();
                            })
                            .log_err();
                    }));
                })),
        );
        if let Some(page) = page {
            if page.rows.is_empty() {
                tree = tree.child(
                    Label::new(t("No matching objects"))
                        .color(Color::Muted)
                        .size(LabelSize::Small),
                );
            }
            for (index, row) in page.rows.iter().enumerate() {
                let Some(name) = row.first().and_then(Clone::clone) else {
                    continue;
                };
                let source = target.clone();
                let panel = cx.entity();
                let kind = row.get(1).and_then(Clone::clone).unwrap_or_default();
                tree = tree.child(
                    ListItem::new(("routine", index))
                        .indent_level(1)
                        .indent_step_size(px(16.))
                        .start_slot(
                            Icon::new(IconName::Code)
                                .size(IconSize::Small)
                                .color(Color::Accent),
                        )
                        .child(Label::new(name.clone()).truncate())
                        .end_slot(Label::new(kind).color(Color::Muted).size(LabelSize::XSmall))
                        .on_click(move |_, window, cx| {
                            console::open(
                                panel.clone(),
                                source.clone(),
                                Operation::Routine(name.clone()),
                                None,
                                window,
                                cx,
                            )
                        }),
                );
            }
            if page.truncated {
                tree = tree.child(Label::new(t("Object list truncated")).color(Color::Warning));
            }
        }
        tree
    }
}
