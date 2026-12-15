use super::*;

#[derive(Default)]
pub(crate) struct Databases {
    branches: HashMap<String, Branch>,
    current: Option<String>,
    requested: Option<String>,
    generation: Uuid,
}

struct LoadFailure {
    message: String,
    filter: String,
    cursor: u64,
}

pub(crate) struct Branch {
    connection: Connection,
    pending: Option<Task<()>>,
    error: Option<LoadFailure>,
    loaded: bool,
    tables_folded: bool,
    filter: Option<Entity<Editor>>,
    cursor: u64,
    back: Vec<u64>,
}

impl Branch {
    pub(crate) fn loading(&self) -> bool {
        self.pending.is_some()
    }

    #[cfg(all(test, target_os = "macos"))]
    pub(crate) fn filter_editor(&self) -> Option<Entity<Editor>> {
        self.filter.clone()
    }
}

impl Databases {
    pub(crate) fn sessions(&self) -> impl Iterator<Item = &Session> {
        self.branches
            .values()
            .map(|branch| &branch.connection.session)
    }

    pub(crate) fn connection_mut(&mut self, source: &Source) -> Option<&mut Connection> {
        self.branches
            .get_mut(&source.database)
            .map(|branch| &mut branch.connection)
            .filter(|connection| connection.session.source() == source)
    }

    fn current(&self) -> Option<&Connection> {
        let branch = self.branches.get(self.current.as_ref()?)?;
        Some(&branch.connection)
    }
}

impl DatabasePanel {
    pub(crate) fn active_connection(&self, id: Uuid) -> Option<&Connection> {
        self.databases
            .get(&id)
            .and_then(Databases::current)
            .or_else(|| self.connections.get(&id))
    }

    pub(crate) fn active_generation(&self, id: Uuid) -> Option<Uuid> {
        self.databases.get(&id).map(|tree| tree.generation)
    }

    pub(crate) fn active_connection_mut(&mut self, id: Uuid) -> Option<&mut Connection> {
        if let Some(tree) = self.databases.get_mut(&id)
            && let Some(name) = &tree.current
        {
            return tree
                .branches
                .get_mut(name)
                .map(|branch| &mut branch.connection);
        }
        self.connections.get_mut(&id)
    }

    pub(crate) fn database_branch(&self, source: &Source) -> Option<&Branch> {
        self.databases
            .get(&source.id)?
            .branches
            .get(&source.database)
            .filter(|branch| branch.connection.session.source() == source)
    }

    fn branch_mut(&mut self, source: &Source) -> Option<&mut Branch> {
        self.databases
            .get_mut(&source.id)?
            .branches
            .get_mut(&source.database)
            .filter(|branch| branch.connection.session.source() == source)
    }

    pub(crate) fn tree_connection(&self, source: &Source) -> Option<&Connection> {
        let root = self.connections.get(&source.id)?;
        if root.session.source() == source {
            return Some(root);
        }
        self.database_branch(source)
            .map(|branch| &branch.connection)
    }

    pub(crate) fn select_branch(&mut self, id: Uuid, name: Option<String>) {
        let Some(tree) = self.databases.get_mut(&id) else {
            return;
        };
        if name
            .as_ref()
            .is_some_and(|name| !tree.branches.get(name).is_some_and(|branch| branch.loaded))
        {
            return;
        }
        if name.is_some() {
            tree.requested = None;
        }
        if tree.current == name {
            return;
        }
        // Keep the old branch visible, but never let its grant follow the toolbar target.
        let revoked = tree
            .current
            .as_ref()
            .and_then(|current| tree.branches.get_mut(current))
            .filter(|branch| branch.connection.session.grant() != Grant::None)
            .map(|branch| {
                let old = &mut branch.connection.session;
                let id = old.id;
                let source = old.source().clone();
                old.close();
                *old = old.renew(Grant::None);
                branch.pending = None;
                branch.connection.columns.clear();
                branch.connection.revision = Uuid::new_v4();
                (id, source)
            });
        tree.current = name;
        tree.generation = Uuid::new_v4();
        if let Some((key, source)) = revoked {
            self.catalogs.remove(&key);
            self.clear_children(&source);
            self.results.retain(|entry| entry.session.active());
        }
    }

    fn collapse_database(&mut self, source: &Source) {
        if self
            .databases
            .get(&source.id)
            .is_some_and(|tree| tree.current.as_ref() == Some(&source.database))
        {
            self.select_branch(source.id, None);
        }
        let Some(tree) = self.databases.get_mut(&source.id) else {
            return;
        };
        if tree.requested.as_ref() == Some(&source.database) {
            tree.requested = None;
        }
        if let Some(branch) = tree.branches.remove(&source.database) {
            self.catalogs.remove(&branch.connection.session.id);
        }
        self.clear_children(source);
    }

    pub(crate) fn reconcile_databases(
        &mut self,
        id: Uuid,
        initial: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(root) = self
            .connections
            .get(&id)
            .filter(|root| root.session.source().lists_databases())
        else {
            return;
        };
        self.databases.entry(id).or_default();
        let default = root.session.configured_source();
        if initial && !default.database.is_empty() {
            self.toggle_database(default.clone(), window, cx);
            return;
        }
        if root.filter.is_empty()
            && root.page.next.is_none()
            && !root.page.truncated
            && self.cursors.get(&id).copied().unwrap_or_default() == 0
        {
            let visible = root
                .page
                .rows
                .iter()
                .filter_map(|row| row.first()?.as_deref())
                .collect::<std::collections::HashSet<_>>();
            let removed = self
                .databases
                .get(&id)
                .into_iter()
                .flat_map(Databases::sessions)
                .map(Session::source)
                .filter(|source| !visible.contains(source.database.as_str()))
                .cloned()
                .collect::<Vec<_>>();
            for source in removed {
                self.collapse_database(&source);
            }
        }
    }

    pub(crate) fn toggle_database(
        &mut self,
        source: Source,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.database_branch(&source).is_some() {
            self.collapse_database(&source);
            cx.notify();
            return;
        }
        let Some(root) = self.connections.get(&source.id) else {
            return;
        };
        if !root.session.source().lists_databases()
            || source.database.is_empty()
            || (root.session.configured_source() != &source
                && !root
                    .page
                    .rows
                    .iter()
                    .any(|row| row.first().and_then(Option::as_ref) == Some(&source.database)))
        {
            return;
        }
        let session = match root.session.database_probe(source.database.clone()) {
            Ok(session) if session.source() == &source => session,
            Ok(_) => return,
            Err(error) => {
                self.error(t(&error.to_string()));
                cx.notify();
                return;
            }
        };
        let tree = self.databases.entry(source.id).or_default();
        tree.requested = Some(source.database.clone());
        tree.branches.insert(
            source.database.clone(),
            Branch {
                connection: Connection {
                    session,
                    revision: Uuid::new_v4(),
                    page: Page::default(),
                    filter: String::new(),
                    columns: Default::default(),
                },
                pending: None,
                error: None,
                loaded: false,
                tables_folded: false,
                filter: None,
                cursor: 0,
                back: Vec::new(),
            },
        );
        self.load_database(&source, String::new(), 0, window, cx);
    }

    pub(crate) fn refresh_database(
        &mut self,
        source: &Source,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(branch) = self.database_branch(source) {
            self.load_database(
                source,
                branch.connection.filter.clone(),
                branch.cursor,
                window,
                cx,
            );
        }
    }

    fn load_database(
        &mut self,
        source: &Source,
        filter: String,
        cursor: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Ok((session, credential)) = self.tree_session(source) else {
            return;
        };
        let Some(branch) = self.branch_mut(source) else {
            return;
        };
        let request = Self::execute(
            session.clone(),
            credential,
            None,
            Operation::Catalog {
                filter: filter.clone(),
                cursor,
            },
            Actor::User,
            false,
            window,
            cx,
        );
        branch.error = None;
        let source = source.clone();
        branch.pending = Some(cx.spawn(async move |panel, cx| {
            let result = request.await;
            panel
                .update(cx, |panel, cx| {
                    if !session.active()
                        || !panel
                            .database_branch(&source)
                            .is_some_and(|branch| branch.connection.session.id == session.id)
                    {
                        return;
                    }
                    if result.is_ok() {
                        panel.invalidate_metadata(&source);
                        panel.clear_children(&source);
                        panel.catalogs.remove(&session.id);
                    }
                    let Some(branch) = panel.branch_mut(&source) else {
                        return;
                    };
                    branch.pending = None;
                    match result {
                        Ok(page) => {
                            if cursor == 0 {
                                branch.back.clear();
                            } else if branch.back.last() == Some(&cursor) {
                                branch.back.pop();
                            } else if cursor != branch.cursor {
                                branch.back.push(branch.cursor);
                            }
                            branch.cursor = cursor;
                            branch.connection.filter = filter;
                            branch.connection.page = page;
                            branch.connection.revision = Uuid::new_v4();
                            branch.connection.columns.clear();
                            branch.loaded = true;
                            if panel.databases.get(&source.id).is_some_and(|tree| {
                                tree.requested.as_ref() == Some(&source.database)
                            }) {
                                panel.select_branch(source.id, Some(source.database));
                            }
                        }
                        Err(error) => {
                            branch.error = Some(LoadFailure {
                                message: t(&error.to_string()).into(),
                                filter,
                                cursor,
                            })
                        }
                    }
                    cx.notify();
                })
                .log_err();
        }));
        cx.notify();
    }
}

#[derive(Clone, Copy)]
enum Row {
    Database,
    Tables,
    Filter,
    Object(TreeRow),
    Routines,
    Routine(usize),
    Empty,
    Truncated,
    Error,
    Pager,
}

impl DatabasePanel {
    pub(crate) fn cancel_branch_load(&mut self, source: &Source) {
        if let Some(branch) = self.branch_mut(source) {
            branch.pending = None;
        }
    }

    fn database_rows(&self, source: &Source) -> Vec<Row> {
        let mut rows = vec![Row::Database];
        let Some(branch) = self.database_branch(source) else {
            return rows;
        };
        if branch.error.is_some() {
            rows.push(Row::Error);
        }
        if !branch.loaded {
            return rows;
        }
        rows.push(Row::Tables);
        if !branch.tables_folded {
            if branch.filter.is_some() {
                rows.push(Row::Filter);
            }
            rows.extend(
                self.object_rows(&branch.connection)
                    .into_iter()
                    .map(Row::Object),
            );
            if branch.connection.page.rows.is_empty() {
                rows.push(Row::Empty);
            }
            if branch.connection.page.truncated {
                rows.push(Row::Truncated);
            }
            if branch.connection.page.next.is_some() || !branch.back.is_empty() {
                rows.push(Row::Pager);
            }
        }
        rows.push(Row::Routines);
        if let Some(Routines::Ready(page)) =
            self.routines.get(&(source.id, source.database.clone()))
        {
            rows.extend((0..page.rows.len()).map(Row::Routine));
            if page.rows.is_empty() {
                rows.push(Row::Empty);
            }
            if page.truncated {
                rows.push(Row::Truncated);
            }
        }
        rows
    }

    pub(crate) fn database_list(&self, root: &Connection, cx: &Context<Self>) -> impl IntoElement {
        let id = root.session.source().id;
        let revision = root.revision;
        let mut targets = Vec::new();
        let mut rows = Vec::new();
        let names = root
            .page
            .rows
            .iter()
            .filter_map(|row| row.first()?.as_ref());
        let default = root.session.configured_source();
        let pinned = !default.database.is_empty()
            && root.filter.is_empty()
            && (root.page.next.is_some() || self.database_branch(default).is_some())
            && self.cursors.get(&id).copied().unwrap_or_default() == 0
            && !names.clone().any(|name| name == &default.database);
        for name in pinned.then_some(&default.database).into_iter().chain(names) {
            let mut target = root.session.source().clone();
            target.database.clone_from(name);
            let index = targets.len();
            rows.extend(
                self.database_rows(&target)
                    .into_iter()
                    .map(|row| (index, row)),
            );
            targets.push(target);
        }
        let count = rows.len();
        let mut tree = v_flex().w_full().flex_none().pl(px(14.));
        if count == 0 {
            tree = tree.child(
                div().pl_6().child(
                    Label::new(t("No matching objects"))
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                ),
            );
        } else {
            tree = tree.child(
                uniform_list(
                    SharedString::from(format!("databases-{revision}")),
                    count,
                    cx.processor(move |panel, range: std::ops::Range<usize>, _, cx| {
                        if !panel
                            .connections
                            .get(&id)
                            .is_some_and(|root| root.revision == revision)
                        {
                            return Vec::new();
                        }
                        range
                            .filter_map(|index| {
                                let &(target, row) = rows.get(index)?;
                                panel.database_row(targets.get(target)?, row, index, cx)
                            })
                            .collect()
                    }),
                )
                .w_full()
                .h(rems(1.75 * count.min(24) as f32)),
            );
        }
        tree.children(self.page_controls(root, cx))
    }

    fn database_row(
        &self,
        source: &Source,
        row: Row,
        index: usize,
        cx: &Context<Self>,
    ) -> Option<AnyElement> {
        if matches!(row, Row::Database) {
            return Some(self.database_node(source, index, cx));
        }
        let branch = self.database_branch(source)?;
        match row {
            Row::Database => None,
            Row::Tables => Some(self.table_header(source, branch, index, cx)),
            Row::Object(row) => self.render_object(&branch.connection, row, index, cx),
            Row::Routines => Some(self.routine_header(source, index, cx)),
            Row::Routine(item) => {
                let Routines::Ready(page) =
                    self.routines.get(&(source.id, source.database.clone()))?
                else {
                    return None;
                };
                routine_row(cx.entity(), source, index, page.rows.get(item)?)
            }
            Row::Empty | Row::Truncated => {
                let truncated = matches!(row, Row::Truncated);
                Some(
                    h_flex()
                        .h(rems(1.75))
                        .pl_12()
                        .child(
                            Label::new(if truncated {
                                t("Object list truncated")
                            } else {
                                t("No matching objects")
                            })
                            .size(LabelSize::Small)
                            .color(if truncated {
                                Color::Warning
                            } else {
                                Color::Muted
                            }),
                        )
                        .into_any_element(),
                )
            }
            Row::Error => {
                let error = branch.error.as_ref()?;
                let message = error.message.clone();
                let filter = error.filter.clone();
                let cursor = error.cursor;
                let target = source.clone();
                Some(
                    h_flex()
                        .w_full()
                        .pl_8()
                        .min_w_0()
                        .gap_1()
                        .h(rems(1.75))
                        .child(
                            Button::new(("retry-database", index), t("Retry"))
                                .label_size(LabelSize::Small)
                                .on_click(cx.listener(move |panel, _, window, cx| {
                                    panel.load_database(&target, filter.clone(), cursor, window, cx)
                                })),
                        )
                        .child(
                            Label::new(message.clone())
                                .single_line()
                                .truncate()
                                .size(LabelSize::Small)
                                .color(Color::Error),
                        )
                        .id(("branch-error", index))
                        .tooltip(Tooltip::text(message))
                        .into_any_element(),
                )
            }
            Row::Pager => self
                .page_controls(&branch.connection, cx)
                .map(|row| row.into_any_element()),
            Row::Filter => {
                let input = branch.filter.clone()?;
                let filter = input.clone();
                let source = source.clone();
                Some(
                    h_flex()
                        .w_full()
                        .pl_8()
                        .pr_1()
                        .gap_1()
                        .h(rems(1.75))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .px_2()
                                .py_0p5()
                                .rounded_md()
                                .border_1()
                                .border_color(cx.theme().colors().border)
                                .bg(cx.theme().colors().editor_background)
                                .child(input),
                        )
                        .child(
                            IconButton::new(
                                ("apply-table-filter", index),
                                IconName::MagnifyingGlass,
                            )
                            .aria_label(t("Filter objects"))
                            .tooltip(Tooltip::text(t("Filter objects")))
                            .on_click(cx.listener(
                                move |panel, _, window, cx| {
                                    panel.load_database(
                                        &source,
                                        filter.read(cx).text(cx),
                                        0,
                                        window,
                                        cx,
                                    )
                                },
                            )),
                        )
                        .into_any_element(),
                )
            }
        }
    }

    fn database_node(&self, source: &Source, index: usize, cx: &Context<Self>) -> AnyElement {
        let branch = self.database_branch(source);
        let expanded = branch.is_some();
        let current = self
            .active_connection(source.id)
            .is_some_and(|current| current.session.source() == source);
        let toggle = || {
            let target = source.clone();
            cx.listener(move |panel, event: &gpui::ClickEvent, window, cx| {
                cx.stop_propagation();
                if event.click_count() < 2 {
                    panel.toggle_database(target.clone(), window, cx);
                }
            })
        };
        let name = source.database.clone();
        let row = ListItem::new(("database", index))
            .height(rems(1.75))
            .indent_level(1)
            .indent_step_size(px(14.))
            .aria_role(gpui::Role::Button)
            .aria_label(SharedString::from(name.clone()))
            .toggle(expanded)
            .always_show_disclosure_icon(true)
            .on_toggle(toggle())
            .on_click(toggle())
            .start_slot(
                Icon::new(IconName::Database)
                    .size(IconSize::Small)
                    .color(if current { Color::Accent } else { Color::Muted }),
            )
            .child(
                Label::new(name.clone())
                    .single_line()
                    .truncate()
                    .when(current, |label| {
                        label.color(Color::Accent).weight(gpui::FontWeight::MEDIUM)
                    }),
            )
            .when_some(branch, |row, branch| {
                if branch.pending.is_some() {
                    row.end_slot(ui::SpinnerLabel::new())
                } else {
                    row
                }
            });
        let panel = cx.entity();
        let target = source.clone();
        let loaded = branch.is_some_and(|branch| branch.loaded);
        right_click_menu(("database-menu", index))
            .trigger(move |active, _, _| row.toggle_state(active).tooltip(Tooltip::text(name)))
            .menu(move |window, cx| {
                ContextMenu::build(window, cx, |menu, _, _| {
                    let toggle = {
                        let (panel, target) = (panel.clone(), target.clone());
                        move |window: &mut Window, cx: &mut App| {
                            panel.update(cx, |panel, cx| {
                                panel.toggle_database(target.clone(), window, cx)
                            });
                        }
                    };
                    menu.item(query_action(&panel, &target, t("New query"), String::new()))
                        .item(
                            ContextMenuEntry::new(if expanded {
                                t("Collapse")
                            } else {
                                t("Expand")
                            })
                            .icon(if expanded {
                                IconName::ChevronDown
                            } else {
                                IconName::ChevronRight
                            })
                            .handler(toggle),
                        )
                        .when(expanded, |menu| {
                            let (panel, target) = (panel.clone(), target.clone());
                            menu.item(
                                ContextMenuEntry::new(t("Refresh"))
                                    .icon(IconName::RotateCw)
                                    .handler(move |window, cx| {
                                        panel.update(cx, |panel, cx| {
                                            panel.refresh_database(&target, window, cx)
                                        });
                                    }),
                            )
                        })
                        .when(loaded && !current, |menu| {
                            let (panel, target) = (panel.clone(), target.clone());
                            menu.item(
                                ContextMenuEntry::new(t("Set as active database"))
                                    .icon(IconName::Database)
                                    .handler(move |_, cx| {
                                        panel.update(cx, |panel, cx| {
                                            panel.select_branch(
                                                target.id,
                                                Some(target.database.clone()),
                                            );
                                            cx.notify();
                                        });
                                    }),
                            )
                        })
                        .when(loaded, |menu| {
                            let (panel, source) = (panel.clone(), target.clone());
                            menu.separator().item(
                                ContextMenuEntry::new(t("ER Diagram"))
                                    .icon(IconName::GitGraph)
                                    .handler(move |window, cx| {
                                        schema::open(
                                            panel.clone(),
                                            source.clone(),
                                            schema::Mode::Diagram,
                                            window,
                                            cx,
                                        )
                                    }),
                            )
                        })
                        .when(loaded && !target.production && !target.read_only, |menu| {
                            let (panel, source) = (panel.clone(), target.clone());
                            menu.item(
                                ContextMenuEntry::new(t("Import data"))
                                    .icon(IconName::File)
                                    .handler(move |window, cx| {
                                        schema::open(
                                            panel.clone(),
                                            source.clone(),
                                            schema::Mode::Import,
                                            window,
                                            cx,
                                        )
                                    }),
                            )
                        })
                        .separator()
                        .item(
                            ContextMenuEntry::new(t("Copy name"))
                                .icon(IconName::Copy)
                                .handler({
                                    let name = target.database.clone();
                                    move |_, cx| {
                                        cx.write_to_clipboard(ClipboardItem::new_string(
                                            name.clone(),
                                        ))
                                    }
                                }),
                        )
                })
            })
            .into_any_element()
    }

    fn table_header(
        &self,
        source: &Source,
        branch: &Branch,
        index: usize,
        cx: &Context<Self>,
    ) -> AnyElement {
        let toggle = || {
            let target = source.clone();
            cx.listener(move |panel, _: &gpui::ClickEvent, _, cx| {
                cx.stop_propagation();
                if let Some(branch) = panel.branch_mut(&target) {
                    branch.tables_folded = !branch.tables_folded;
                    cx.notify();
                }
            })
        };
        let page = &branch.connection.page;
        let count = format!(
            "{}{}",
            page.rows.len(),
            if page.next.is_some() { "+" } else { "" }
        );
        let target = source.clone();
        ListItem::new(("database-tables", index))
            .height(rems(1.75))
            .indent_level(2)
            .indent_step_size(px(14.))
            .toggle(!branch.tables_folded)
            .always_show_disclosure_icon(true)
            .on_toggle(toggle())
            .on_click(toggle())
            .start_slot(
                Icon::new(IconName::Folder)
                    .size(IconSize::Small)
                    .color(Color::Muted),
            )
            .child(
                Label::new(t("Tables and views"))
                    .single_line()
                    .truncate()
                    .size(LabelSize::Small),
            )
            .end_slot(
                h_flex()
                    .gap_1()
                    .child(
                        Label::new(count)
                            .size(LabelSize::XSmall)
                            .color(Color::Muted),
                    )
                    .child(
                        IconButton::new(("table-filter", index), IconName::Filter)
                            .icon_size(IconSize::Small)
                            .toggle_state(branch.filter.is_some())
                            .aria_label(t("Filter objects"))
                            .tooltip(Tooltip::text(t("Filter objects")))
                            .on_click(cx.listener(move |panel, _, window, cx| {
                                cx.stop_propagation();
                                let Some(branch) = panel.branch_mut(&target) else {
                                    return;
                                };
                                branch.tables_folded = false;
                                if branch.filter.take().is_some() {
                                    panel.load_database(&target, String::new(), 0, window, cx);
                                } else {
                                    let input = cx.new(|cx| {
                                        let mut editor = Editor::single_line(window, cx);
                                        editor.set_placeholder_text(
                                            t("Filter objects"),
                                            window,
                                            cx,
                                        );
                                        editor
                                    });
                                    input.focus_handle(cx).focus(window, cx);
                                    branch.filter = Some(input);
                                }
                                cx.notify();
                            })),
                    ),
            )
            .into_any_element()
    }

    pub(crate) fn apply_table_filter(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(tree) = self.selected.and_then(|id| self.databases.get(&id)) else {
            return false;
        };
        let Some((source, filter)) = tree.branches.values().find_map(|branch| {
            let input = branch.filter.as_ref()?;
            input.focus_handle(cx).is_focused(window).then(|| {
                (
                    branch.connection.session.source().clone(),
                    input.read(cx).text(cx),
                )
            })
        }) else {
            return false;
        };
        self.load_database(&source, filter, 0, window, cx);
        true
    }
}

impl DatabasePanel {
    pub(super) fn page_state(&self, source: &Source) -> (Option<u64>, bool) {
        if let Some(branch) = self.database_branch(source) {
            (branch.back.last().copied(), branch.pending.is_some())
        } else {
            (
                self.back
                    .get(&source.id)
                    .and_then(|history| history.last())
                    .copied(),
                self.refresh.is_some(),
            )
        }
    }

    pub(super) fn change_catalog_page(
        &mut self,
        source: &Source,
        filter: String,
        cursor: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.database_branch(source).is_some() {
            self.load_database(source, filter, cursor, window, cx);
        } else {
            self.connect(source.clone(), filter, cursor, window, cx);
        }
    }
    #[cfg(test)]
    pub(crate) fn take_branch_task(&mut self, source: &Source) -> Option<Task<()>> {
        self.branch_mut(source)?.pending.take()
    }
}
