mod clauses;
use super::*;
use database_core::{Actor, FilterOperator, Request, TableFilter, TableSort, TableView};
use gpui::{DismissEvent, WeakEntity};
use gpui_tokio::Tokio;
use ui::{ContextMenu, ContextMenuEntry, PopoverMenu, t};
use workspace::ModalView;

#[derive(Clone)]
pub(super) struct Location {
    object: String,
    offset: u64,
    previous: Vec<u64>,
    options: TableView,
}

#[derive(Default)]
pub(super) struct BrowseState {
    clauses: Option<clauses::Clauses>,
    history: Vec<TableView>,
    failed: Option<TableView>,
    count: Option<(uuid::Uuid, u64)>,
    counting: Option<Task<()>>,
}

impl Location {
    fn first(object: String, options: TableView) -> Self {
        Self {
            object,
            offset: 0,
            previous: vec![],
            options,
        }
    }

    fn operation(&self) -> Operation {
        Operation::Browse {
            object: self.object.clone(),
            offset: self.offset,
        }
    }
}

const OPERATORS: [FilterOperator; 10] = [
    FilterOperator::Equal,
    FilterOperator::NotEqual,
    FilterOperator::Contains,
    FilterOperator::StartsWith,
    FilterOperator::Greater,
    FilterOperator::GreaterEqual,
    FilterOperator::Less,
    FilterOperator::LessEqual,
    FilterOperator::IsNull,
    FilterOperator::IsNotNull,
];

fn label(op: FilterOperator) -> &'static str {
    match op {
        FilterOperator::Equal => "=",
        FilterOperator::NotEqual => "≠",
        FilterOperator::Contains => t("Contains"),
        FilterOperator::StartsWith => t("Starts with"),
        FilterOperator::Greater => ">",
        FilterOperator::GreaterEqual => "≥",
        FilterOperator::Less => "<",
        FilterOperator::LessEqual => "≤",
        FilterOperator::IsNull => "IS NULL",
        FilterOperator::IsNotNull => "IS NOT NULL",
    }
}

fn takes_value(op: FilterOperator) -> bool {
    !matches!(op, FilterOperator::IsNull | FilterOperator::IsNotNull)
}

pub(in crate::console) fn summary(page: &Page) -> String {
    page.table_view
        .as_ref()
        .map(summary_for)
        .unwrap_or_default()
}

fn summary_for(options: &TableView) -> String {
    let mut parts = Vec::new();
    for filter in &options.filters {
        let operator = label(filter.operator);
        let column = &filter.column;
        if takes_value(filter.operator) {
            let value = serde_json::Value::String(filter.value.clone());
            parts.push(format!("{column} {operator} {value}"));
        } else {
            parts.push(format!("{column} {operator}"));
        }
    }
    let mut text = parts.join(" AND ");
    if !options.sort.is_empty() {
        let order = options
            .sort
            .iter()
            .map(|sort| {
                format!(
                    "{} {}",
                    sort.column,
                    if sort.descending { "↓" } else { "↑" }
                )
            })
            .collect::<Vec<_>>()
            .join(", ");
        if !text.is_empty() {
            text.push_str(" · ");
        }
        text.push_str(&order);
    }
    text
}

impl Console {
    pub(super) fn location(&self) -> Option<Location> {
        let Operation::Browse { object, offset } = &self.operation else {
            return None;
        };
        Some(Location {
            object: object.clone(),
            offset: *offset,
            previous: self.previous.clone(),
            options: self
                .page
                .as_ref()
                .and_then(|page| page.table_view.clone())
                .unwrap_or_default(),
        })
    }

    pub(super) fn clear_browse_state(&mut self) {
        self.browse_state = BrowseState::default();
    }

    pub(super) fn matching_count(&self) -> Option<u64> {
        self.browse_state
            .count
            .filter(|(id, _)| Some(*id) == self.page.as_ref().and_then(|page| page.result_id))
            .map(|(_, count)| count)
    }

    pub(super) fn count_rows(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(page) = self.page.clone() else {
            return;
        };
        if self.browse_state.counting.take().is_some() {
            cx.notify();
            return;
        }
        if self.snapshot
            || self.has_drafts()
            || self.execution.manual()
            || !self.current_page(&page, cx)
            || page.table_origin.is_none()
        {
            return;
        }
        let Some(id) = page.result_id else { return };
        let Ok((session, credential)) = self.panel.read(cx).query_session(&self.source) else {
            return;
        };
        let secret = crate::read_secret(&session, credential, cx);
        let operation = self.operation.clone();
        #[cfg(test)]
        let audit = cx.global::<crate::tests::Audit>().0.clone();
        #[cfg(not(test))]
        let audit = paths::database_dir().join("database-audit.log");
        let request = cx.spawn(async move |_, cx| {
            let secret = secret.await?;
            Tokio::spawn_result(cx, async move {
                Request::prepare(session, Actor::User, operation, audit)
                    .await?
                    .count_table(secret, &page)
                    .await
            })
            .await
        });
        self.browse_state.counting = Some(cx.spawn_in(window, async move |view, cx| {
            let result = request.await;
            view.update(cx, |view, cx| {
                view.browse_state.counting = None;
                if view.target_active(cx)
                    && view.page.as_ref().and_then(|page| page.result_id) == Some(id)
                {
                    match result {
                        Ok(total) => view.browse_state.count = Some((id, total)),
                        Err(_) => view.error = Some(t("Could not count matching rows").into()),
                    }
                }
                cx.notify();
            })
            .log_err();
        }));
        cx.notify();
    }

    pub(super) fn read_table(
        &self,
        operation: Operation,
        options: TableView,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<anyhow::Result<Page>> {
        let (session, credential) = match self.panel.read(cx).query_session(&self.source) {
            Ok(session) => session,
            Err(error) => return Task::ready(Err(error)),
        };
        if self.source.engine.is_sql() && options != TableView::default() {
            let secret = crate::read_secret(&session, credential, cx);
            #[cfg(test)]
            let audit = cx.global::<crate::tests::Audit>().0.clone();
            #[cfg(not(test))]
            let audit = paths::database_dir().join("database-audit.log");
            cx.spawn(async move |_, cx| {
                let secret = secret.await?;
                Tokio::spawn_result(cx, async move {
                    Request::prepare(session, Actor::User, operation, audit)
                        .await?
                        .browse_table(secret, options)
                        .await
                })
                .await
            })
        } else {
            DatabasePanel::run(
                self.panel.clone(),
                self.source.clone(),
                operation,
                window,
                cx,
            )
        }
    }

    fn change_view(&mut self, location: Location, window: &mut Window, cx: &mut Context<Self>) {
        if self.running.is_some()
            || self.exporting.is_some()
            || self.has_drafts()
            || !self.check_target(cx)
        {
            return;
        }
        if self.execution.manual() {
            self.error = Some(t("Finish the current transaction first").into());
            cx.notify();
            return;
        }
        let operation = location.operation();
        let Ok((active, _)) = self.panel.read(cx).query_session(&self.source) else {
            return;
        };
        let started = Instant::now();
        self.browse_state.counting = None;
        let options = location.options.clone();
        let request = self.read_table(operation.clone(), location.options, window, cx);
        self.error = None;
        self.export_status = None;
        // Commit the cursor, history and selection together. A failed request must
        // leave the old rows attached to the operation that actually produced them.
        self.running = Some(cx.spawn_in(window, async move |view, cx| {
            let result = request.await;
            view.update_in(cx, |view, window, cx| {
                view.running = None;
                if !active.active() || !view.target_active(cx) {
                    view.error = Some(t("Data source changed. Reopen the console").into());
                } else {
                    match result {
                        Ok(page) => {
                            if !options.filters.is_empty() || !options.sort.is_empty() {
                                let history = &mut view.browse_state.history;
                                history.retain(|item| item != &options);
                                history.insert(0, options);
                                history.truncate(12);
                            }
                            view.browse_state.failed = None;
                            view.park_result();
                            view.execution.clear_results();
                            view.previous = location.previous;
                            view.operation = operation;
                            view.browse_location = None;
                            view.elapsed = Some(started.elapsed().as_millis());
                            view.selection = None;
                            view.detail = None;
                            let focused = view.interaction.read(cx).focus_handle.is_focused(window);
                            view.interaction = cx.new(|cx| TableInteractionState::new(cx));
                            if focused {
                                view.interaction
                                    .read(cx)
                                    .focus_handle
                                    .clone()
                                    .focus(window, cx);
                            }
                            view.present(page, window, cx);
                        }
                        Err(error) => {
                            view.browse_state.failed = Some(options);
                            view.error = Some(t(&error.to_string()).to_owned().into());
                        }
                    }
                }
                cx.notify();
            })
            .log_err();
        }));
        cx.notify();
    }

    pub(super) fn refresh_rows(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(location) = self.location() {
            self.change_view(location, window, cx);
        }
    }

    pub(super) fn turn_page(&mut self, next: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(mut location) = self.location() else {
            return;
        };
        if next {
            let Some(cursor) = self.page.as_ref().and_then(|page| page.next) else {
                return;
            };
            if location.previous.len() == 256 {
                location.previous.remove(0);
            }
            location.previous.push(location.offset);
            location.offset = cursor;
        } else if let Some(cursor) = location.previous.pop() {
            location.offset = cursor;
        } else {
            return;
        }
        self.change_view(location, window, cx);
    }

    pub(super) fn switch_object(
        &mut self,
        describe: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(object) = self.object.clone() else {
            return;
        };
        if self.has_drafts() {
            return;
        }
        if describe {
            if let Some(location) = self.location() {
                self.browse_location = Some(location);
            }
            self.execute(Operation::Describe(object), window, cx);
        } else {
            let location = self
                .location()
                .or_else(|| self.browse_location.clone())
                .filter(|location| location.object == object)
                .unwrap_or_else(|| Location::first(object, TableView::default()));
            self.change_view(location, window, cx);
        }
    }

    pub(super) fn apply_options(
        &mut self,
        options: TableView,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Operation::Browse { object, .. } = &self.operation else {
            return;
        };
        self.change_view(Location::first(object.clone(), options), window, cx);
    }

    pub(super) fn header_decorations(&self, name: &str, page: &Page) -> Vec<AnyElement> {
        let mut decorations = Vec::new();
        if let Some(options) = &page.table_view {
            if options.filters.iter().any(|filter| filter.column == name) {
                decorations.push(
                    Icon::new(IconName::Filter)
                        .size(IconSize::XSmall)
                        .color(Color::Accent)
                        .into_any_element(),
                );
            }
            if let Some((priority, sort)) = options
                .sort
                .iter()
                .enumerate()
                .find(|(_, sort)| sort.column == name)
            {
                let arrow = if sort.descending { "↓" } else { "↑" };
                let text = if options.sort.len() > 1 {
                    format!("{arrow}{}", priority + 1)
                } else {
                    arrow.into()
                };
                decorations.push(
                    Label::new(text)
                        .size(LabelSize::Small)
                        .color(Color::Accent)
                        .into_any_element(),
                );
            }
        }
        decorations
    }

    pub(super) fn browse_controls(&self, cx: &Context<Self>) -> Option<AnyElement> {
        if self.detail.is_some() || self.has_drafts() || !self.source.engine.is_sql() {
            return None;
        }
        let location = self.location()?;
        let page = self.page.as_ref()?;
        let busy = self.running.is_some()
            || self.exporting.is_some()
            || self.execution.manual()
            || !self.target_active(cx);
        let busy = busy || self.has_drafts();
        let summary = summary(page);
        let range = if page.rows.is_empty() {
            t("No rows").to_owned()
        } else {
            format!(
                "{}–{}{}",
                location.offset.saturating_add(1),
                location.offset.saturating_add(page.rows.len() as u64),
                if page.next.is_some() { "+" } else { "" }
            )
        };
        let target = cx.weak_entity();
        let current = page.clone();
        let limit = location.options.page_size;
        Some(
            h_flex()
                .w_full()
                .min_w_0()
                .flex_none()
                .px_2()
                .py_0p5()
                .gap_1()
                .flex_wrap()
                .border_b_1()
                .border_color(cx.theme().colors().border_variant)
                .bg(cx.theme().colors().panel_background)
                .child(
                    Button::new("browse-conditions", t("Filter and sort"))
                        .label_size(LabelSize::Small)
                        .start_icon(Icon::new(IconName::Filter).size(IconSize::Small))
                        .toggle_state(!summary.is_empty())
                        .selected_style(ButtonStyle::Filled)
                        .disabled(busy)
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.show_conditions(None, window, cx)
                        })),
                )
                .when(self.browse_state.failed.is_some(), |row| {
                    row.child(
                        Button::new("edit-failed-filter", t("Correct filter"))
                            .label_size(LabelSize::Small)
                            .disabled(busy)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.show_conditions(None, window, cx)
                            })),
                    )
                })
                .map(|row| {
                    let history = self.browse_state.history.clone();
                    let target = cx.weak_entity();
                    let page = page.clone();
                    row.child(
                        PopoverMenu::new("filter-history")
                            .trigger_with_tooltip(
                                tool(
                                    "filter-history-button",
                                    IconName::Clock,
                                    t("Filter history"),
                                )
                                .disabled(busy || history.is_empty()),
                                Tooltip::text(t("Filter history")),
                            )
                            .menu(move |window, cx| {
                                Some(ContextMenu::build(window, cx, |mut menu, _, _| {
                                    for options in &history {
                                        let options = options.clone();
                                        let caption = summary_for(&options);
                                        let target = target.clone();
                                        let page = page.clone();
                                        menu = menu.entry(caption, None, move |window, cx| {
                                            target
                                                .update(cx, |view, cx| {
                                                    if view.current_page(&page, cx) {
                                                        view.apply_options(
                                                            options.clone(),
                                                            window,
                                                            cx,
                                                        );
                                                    }
                                                })
                                                .log_err();
                                        });
                                    }
                                    menu
                                }))
                            }),
                    )
                })
                .children(self.clauses(busy, cx))
                .map(|row| {
                    row.child(
                        tool(
                            "clear-conditions",
                            IconName::Close,
                            t("Clear filter and sort"),
                        )
                        .disabled(busy || summary.is_empty())
                        .on_click(cx.listener(
                            move |this, _, window, cx| {
                                this.apply_options(
                                    TableView {
                                        page_size: limit,
                                        ..Default::default()
                                    },
                                    window,
                                    cx,
                                )
                            },
                        )),
                    )
                })
                .when(self.browse_state.clauses.is_none(), |row| {
                    row.child(div().flex_1())
                })
                .when(page.table_origin.is_some(), |row| {
                    let loading = self.browse_state.counting.is_some();
                    let text = self
                        .matching_count()
                        .map(|total| format!("{} {total}", t("Total")));
                    row.when_some(text, |row, text| {
                        row.child(Label::new(text).size(LabelSize::Small).color(Color::Muted))
                    })
                    .child(
                        tool(
                            "count-all",
                            if loading {
                                IconName::Stop
                            } else {
                                IconName::Hash
                            },
                            if loading {
                                t("Stop counting")
                            } else {
                                t("Count matching rows on server")
                            },
                        )
                        .disabled(busy && !loading)
                        .on_click(cx.listener(|this, _, window, cx| this.count_rows(window, cx))),
                    )
                })
                .child(
                    tool("refresh-data", IconName::RotateCw, t("Refresh"))
                        .tooltip(Tooltip::for_action_title(t("Refresh"), &RefreshRows))
                        .disabled(busy)
                        .on_click(cx.listener(|this, _, window, cx| this.refresh_rows(window, cx))),
                )
                .child(
                    PopoverMenu::new("rows-per-page")
                        .trigger_with_tooltip(
                            Button::new("current-limit", limit.to_string())
                                .label_size(LabelSize::Small)
                                .end_icon(Icon::new(IconName::ChevronDown).size(IconSize::XSmall))
                                .disabled(busy),
                            Tooltip::text(t("Rows per page")),
                        )
                        .menu(move |window, cx| {
                            let view = current.table_view.clone().unwrap_or_default();
                            Some(ContextMenu::build(window, cx, |mut menu, _, _| {
                                menu = menu.header(t("Rows per page"));
                                for size in [25, 50, 100, 200] {
                                    let (target, page) = (target.clone(), current.clone());
                                    let mut options = view.clone();
                                    options.page_size = size;
                                    menu = menu.item(
                                        ContextMenuEntry::new(size.to_string())
                                            .when(size == limit, |item| item.icon(IconName::Check))
                                            .handler(move |window, cx| {
                                                target
                                                    .update(cx, |this, cx| {
                                                        if this.current_page(&page, cx)
                                                            && size != limit
                                                        {
                                                            this.apply_options(
                                                                options.clone(),
                                                                window,
                                                                cx,
                                                            );
                                                        }
                                                    })
                                                    .log_err();
                                            }),
                                    );
                                }
                                menu
                            }))
                        }),
                )
                .child(ui::Divider::vertical())
                .child(
                    tool("first-page", IconName::ArrowLeft, t("First page"))
                        .disabled(busy || location.offset == 0)
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.apply_options(location.options.clone(), window, cx)
                        })),
                )
                .child(
                    tool("previous-page", IconName::ChevronLeft, t("Previous page"))
                        .disabled(busy || self.previous.is_empty())
                        .on_click(
                            cx.listener(|this, _, window, cx| this.turn_page(false, window, cx)),
                        ),
                )
                .child(
                    div()
                        .min_w(rems(6.))
                        .flex_none()
                        .flex()
                        .justify_center()
                        .child(Label::new(range).size(LabelSize::Small).buffer_font(cx)),
                )
                .child(
                    tool("next-page", IconName::ChevronRight, t("Next page"))
                        .disabled(busy || page.next.is_none())
                        .on_click(
                            cx.listener(|this, _, window, cx| this.turn_page(true, window, cx)),
                        ),
                )
                .into_any_element(),
        )
    }
}

impl Console {
    pub(super) fn show_conditions(
        &mut self,
        column: Option<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.running.is_some()
            || self.exporting.is_some()
            || self.execution.manual()
            || self.has_drafts()
        {
            return;
        }
        let (Some(page), Some(location), Some(workspace)) = (
            self.page.clone(),
            self.location(),
            self.panel.read(cx).workspace.upgrade(),
        ) else {
            return;
        };
        if !self.current_page(&page, cx) {
            return;
        }
        let mut location = location;
        if let Some(failed) = &self.browse_state.failed {
            location.options = failed.clone();
        }
        let console = cx.weak_entity();
        window.defer(cx, move |window, cx| {
            workspace.update(cx, |workspace, cx| {
                workspace.toggle_modal(window, cx, |window, cx| {
                    Conditions::new(console, page, location, column, window, cx)
                });
            });
        });
    }

    pub(super) fn browse_menu(
        &self,
        menu: ContextMenu,
        selection: Selection,
        page: &Arc<Page>,
        console: &WeakEntity<Console>,
    ) -> ContextMenu {
        if !self.source.engine.is_sql()
            || self.execution.manual()
            || !matches!(self.operation, Operation::Browse { .. })
        {
            return menu;
        }
        let column = match selection {
            Selection::Cell(_, column) | Selection::Column(column) => column,
            _ => return menu,
        };
        let Some(name) = page.columns.get(column) else {
            return menu;
        };
        let action = |text, icon, change: Action| {
            let console = console.clone();
            let page = page.clone();
            let name = name.clone();
            ContextMenuEntry::new(text)
                .icon(icon)
                .handler(move |window, cx| {
                    console
                        .update(cx, |view, cx| {
                            if !view.current_page(&page, cx) {
                                return;
                            }
                            let mut options = page.table_view.clone().unwrap_or_default();
                            match change {
                                Action::Sort(descending) => {
                                    options.sort = vec![TableSort {
                                        column: name.clone(),
                                        descending,
                                    }];
                                }
                                Action::Equal(row) => {
                                    let Some(value) =
                                        page.rows.get(row).and_then(|row| row.get(column))
                                    else {
                                        return;
                                    };
                                    options.filters.push(TableFilter {
                                        column: name.clone(),
                                        operator: if value.is_some() {
                                            FilterOperator::Equal
                                        } else {
                                            FilterOperator::IsNull
                                        },
                                        value: value.clone().unwrap_or_default(),
                                    });
                                }
                                Action::Configure => {
                                    view.show_conditions(Some(column), window, cx);
                                    return;
                                }
                            }
                            view.apply_options(options, window, cx);
                        })
                        .log_err();
                })
        };
        let mut menu = menu.separator();
        if let Selection::Cell(row, _) = selection
            && !page.truncated
            && page
                .table_view
                .as_ref()
                .is_none_or(|view| view.filters.len() < 4)
            && !page
                .binary_cells
                .get(row)
                .and_then(|flags| flags.get(column))
                .copied()
                .unwrap_or(false)
            && page
                .rows
                .get(row)
                .and_then(|row| row.get(column))
                .is_some_and(|value| {
                    value.as_ref().is_none_or(|value| {
                        value.len() <= 1024 && !value.contains(char::is_control)
                    })
                })
        {
            menu = menu.item(action(
                t("Filter by this value"),
                IconName::Filter,
                Action::Equal(row),
            ));
        }
        menu.header(t("Server"))
            .item(action(
                t("Filter and sort"),
                IconName::Filter,
                Action::Configure,
            ))
            .item(action(
                t("Sort ascending"),
                IconName::ArrowUp,
                Action::Sort(false),
            ))
            .item(action(
                t("Sort descending"),
                IconName::ArrowDown,
                Action::Sort(true),
            ))
    }
}

#[derive(Clone, Copy)]
enum Action {
    Sort(bool),
    Equal(usize),
    Configure,
}

struct Rule {
    column: String,
    operator: FilterOperator,
    input: Entity<Editor>,
}

impl Rule {
    fn new(filter: TableFilter, window: &mut Window, cx: &mut App) -> Self {
        let input = cx.new(|cx| {
            let mut editor = Editor::single_line(window, cx);
            editor.set_show_edit_predictions(Some(false), window, cx);
            editor.set_placeholder_text(t("Value"), window, cx);
            editor.set_text(filter.value, window, cx);
            editor
        });
        Self {
            input,
            column: filter.column,
            operator: filter.operator,
        }
    }
}

struct Conditions {
    console: WeakEntity<Console>,
    page: Arc<Page>,
    object: String,
    focus: FocusHandle,
    filters: Vec<Rule>,
    sort: Vec<TableSort>,
    error: Option<SharedString>,
}

impl ModalView for Conditions {
    fn fade_out_background(&self) -> bool {
        true
    }
}
impl EventEmitter<DismissEvent> for Conditions {}
impl Focusable for Conditions {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.filters
            .iter()
            .rev()
            .find(|rule| takes_value(rule.operator))
            .map(|rule| rule.input.focus_handle(cx))
            .unwrap_or_else(|| self.focus.clone())
    }
}

#[derive(Clone, Copy)]
enum Field {
    Column(usize),
    Operator(usize),
    Sort(usize),
}

impl Conditions {
    fn new(
        console: WeakEntity<Console>,
        page: Arc<Page>,
        location: Location,
        column: Option<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut this = Self {
            console,
            page,
            object: location.object,
            focus: cx.focus_handle(),
            error: None,
            sort: location.options.sort,
            filters: location
                .options
                .filters
                .into_iter()
                .map(|filter| Rule::new(filter, window, cx))
                .collect(),
        };
        if let Some(column) = column
            && this.filters.len() < 4
        {
            this.add_filter(column, window, cx);
        }
        this
    }

    fn add_filter(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        if self.filters.len() >= 4 {
            return;
        }
        let Some(column) = self.page.columns.get(index).cloned() else {
            return;
        };
        let rule = Rule::new(
            TableFilter {
                column,
                operator: FilterOperator::Equal,
                value: String::new(),
            },
            window,
            cx,
        );
        rule.input.focus_handle(cx).focus(window, cx);
        self.filters.push(rule);
        self.error = None;
        cx.notify();
    }

    fn add_sort(&mut self, cx: &mut Context<Self>) {
        if self.sort.len() >= 3 {
            return;
        }
        if let Some(column) = self
            .page
            .columns
            .iter()
            .find(|column| !self.sort.iter().any(|sort| &sort.column == *column))
        {
            self.sort.push(TableSort {
                column: column.clone(),
                descending: false,
            });
            cx.notify();
        }
    }

    fn apply(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let mut filters = Vec::new();
        for rule in &self.filters {
            let value = if takes_value(rule.operator) {
                rule.input.read(cx).text(cx)
            } else {
                String::new()
            };
            filters.push(TableFilter {
                column: rule.column.clone(),
                operator: rule.operator,
                value,
            });
        }
        let page_size = self
            .page
            .table_view
            .as_ref()
            .map_or(MAX_ROWS, |view| view.page_size);
        let options = TableView {
            filters,
            sort: self.sort.clone(),
            page_size,
        };
        let applied = self.console.update(cx, |view, cx| {
            if !view.current_page(&self.page, cx) || view.execution.manual() {
                return false;
            }
            view.apply_options(options, window, cx);
            true
        });
        if applied.unwrap_or(false) {
            cx.emit(DismissEvent);
        } else {
            self.error = Some(t("Results changed. Run the query again.").into());
            cx.notify();
        }
    }

    fn choose(&mut self, field: Field, option: usize, window: &mut Window, cx: &mut Context<Self>) {
        let column = self.page.columns.get(option);
        match field {
            Field::Column(index) => {
                if let (Some(rule), Some(column)) = (self.filters.get_mut(index), column) {
                    rule.column.clone_from(column);
                }
            }
            Field::Sort(index) => {
                if let (Some(order), Some(column)) = (self.sort.get_mut(index), column) {
                    order.column.clone_from(column);
                }
            }
            Field::Operator(index) => {
                if let (Some(rule), Some(operator)) =
                    (self.filters.get_mut(index), OPERATORS.get(option))
                {
                    rule.operator = *operator;
                    if takes_value(*operator) {
                        rule.input.focus_handle(cx).focus(window, cx);
                    }
                }
            }
        }
        self.error = None;
        cx.notify();
    }

    fn picker(&self, field: Field, caption: String, cx: &Context<Self>) -> impl IntoElement {
        let (id, index) = match field {
            Field::Column(index) => ("filter-column", index),
            Field::Operator(index) => ("filter-operator", index),
            Field::Sort(index) => ("sort-column", index),
        };
        let target = cx.weak_entity();
        let page = self.page.clone();
        let sort = self.sort.clone();
        PopoverMenu::new((id, index))
            .trigger(
                Button::new((id, index), caption)
                    .truncate(true)
                    .full_width()
                    .style(ButtonStyle::Outlined)
                    .end_icon(Icon::new(IconName::ChevronDown).size(IconSize::Small)),
            )
            .menu(move |window, cx| {
                let choices = if matches!(field, Field::Operator(_)) {
                    OPERATORS
                        .iter()
                        .enumerate()
                        .map(|(i, op)| (i, label(*op).to_owned()))
                        .collect::<Vec<_>>()
                } else {
                    page.columns
                        .iter()
                        .enumerate()
                        .filter(|(_, name)| match field {
                            Field::Sort(current) => !sort
                                .iter()
                                .enumerate()
                                .any(|(index, order)| current != index && order.column == **name),
                            _ => true,
                        })
                        .map(|(i, name)| (i, name.clone()))
                        .collect()
                };
                Some(ContextMenu::build(window, cx, |mut menu, _, _| {
                    for chunk in choices.chunks(36) {
                        let target = target.clone();
                        if choices.len() <= 36 {
                            menu = add_entries(menu, &target, field, chunk);
                        } else if let (Some((_, first)), Some((_, last))) =
                            (chunk.first(), chunk.last())
                        {
                            let items = chunk.to_vec();
                            menu = menu
                                .submenu(format!("{first} … {last}"), move |menu, _, _| {
                                    add_entries(menu, &target, field, &items)
                                });
                        }
                    }
                    menu
                }))
            })
    }
}

fn add_entries(
    mut menu: ContextMenu,
    target: &WeakEntity<Conditions>,
    field: Field,
    items: &[(usize, String)],
) -> ContextMenu {
    for (option, name) in items {
        let target = target.clone();
        let option = *option;
        menu = menu.entry(name.clone(), None, move |window, cx| {
            target
                .update(cx, |view, cx| view.choose(field, option, window, cx))
                .log_err();
        });
    }
    menu
}

impl Render for Conditions {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let mut body = v_flex()
            .id("view-rules")
            .overflow_y_scroll()
            .max_h(window.viewport_size().height * 0.56)
            .gap_2()
            .child(
                h_flex()
                    .justify_between()
                    .child(
                        Label::new(t("Match all conditions"))
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                    )
                    .child(
                        Button::new("add-filter", t("Add condition"))
                            .label_size(LabelSize::Small)
                            .start_icon(Icon::new(IconName::Plus).size(IconSize::Small))
                            .disabled(self.filters.len() >= 4)
                            .on_click(
                                cx.listener(|this, _, window, cx| this.add_filter(0, window, cx)),
                            ),
                    ),
            );
        for (index, rule) in self.filters.iter().enumerate() {
            body = body.child(
                h_flex()
                    .w_full()
                    .gap_2()
                    .child(div().flex_1().min_w_0().child(self.picker(
                        Field::Column(index),
                        rule.column.clone(),
                        cx,
                    )))
                    .child(div().w(rems(9.)).child(self.picker(
                        Field::Operator(index),
                        label(rule.operator).to_owned(),
                        cx,
                    )))
                    .child(
                        h_flex()
                            .flex_1()
                            .min_w_0()
                            .when(takes_value(rule.operator), |cell| {
                                cell.child(crate::connection::input(&rule.input, cx))
                            }),
                    )
                    .child(
                        IconButton::new(("remove-rule", index), IconName::Close)
                            .aria_label(t("Remove condition"))
                            .tooltip(Tooltip::text(t("Remove condition")))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                if index < this.filters.len() {
                                    this.filters.remove(index);
                                }
                                this.focus_handle(cx).focus(window, cx);
                                cx.notify();
                            })),
                    ),
            );
        }
        body = body
            .child(div().h_px().bg(cx.theme().colors().border))
            .child(
                h_flex()
                    .justify_between()
                    .child(
                        Label::new(t("Sort order"))
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                    )
                    .child(
                        Button::new("add-order", t("Add sort column"))
                            .label_size(LabelSize::Small)
                            .start_icon(Icon::new(IconName::Plus).size(IconSize::Small))
                            .disabled(
                                self.sort.len() >= 3 || self.sort.len() == self.page.columns.len(),
                            )
                            .on_click(cx.listener(|this, _, _, cx| this.add_sort(cx))),
                    ),
            );
        for (index, order) in self.sort.iter().enumerate() {
            body = body.child(
                h_flex()
                    .w_full()
                    .gap_2()
                    .child(
                        div().w(rems(1.5)).child(
                            Label::new((index + 1).to_string())
                                .size(LabelSize::Small)
                                .color(Color::Muted),
                        ),
                    )
                    .child(div().flex_1().min_w_0().child(self.picker(
                        Field::Sort(index),
                        order.column.clone(),
                        cx,
                    )))
                    .child(
                        Button::new(
                            ("direction", index),
                            if order.descending {
                                t("Descending")
                            } else {
                                t("Ascending")
                            },
                        )
                        .start_icon(
                            Icon::new(if order.descending {
                                IconName::ArrowDown
                            } else {
                                IconName::ArrowUp
                            })
                            .size(IconSize::Small),
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if let Some(order) = this.sort.get_mut(index) {
                                order.descending = !order.descending;
                            }
                            cx.notify();
                        })),
                    )
                    .child(
                        IconButton::new(("remove-sort", index), IconName::Close)
                            .aria_label(t("Remove sort column"))
                            .tooltip(Tooltip::text(t("Remove sort column")))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if index < this.sort.len() {
                                    this.sort.remove(index);
                                }
                                cx.notify();
                            })),
                    ),
            );
        }
        v_flex()
            .key_context("TableConditions")
            .track_focus(&self.focus)
            .elevation_2(cx)
            .on_action(cx.listener(|_, _: &menu::Cancel, _, cx| cx.emit(DismissEvent)))
            .on_action(cx.listener(|this, _: &menu::Confirm, window, cx| this.apply(window, cx)))
            .w(rems(42.))
            .max_w(window.viewport_size().width - px(24.))
            .p_3()
            .gap_2()
            .child(
                h_flex()
                    .gap_2()
                    .child(Icon::new(IconName::Filter).size(IconSize::Small))
                    .child(Label::new(t("Filter and sort")).weight(gpui::FontWeight::MEDIUM))
                    .child(
                        Label::new(self.object.clone())
                            .size(LabelSize::Small)
                            .color(Color::Muted)
                            .truncate_middle(),
                    ),
            )
            .child(body)
            .when_some(self.error.clone(), |view, error| {
                view.child(Label::new(error).color(Color::Error))
            })
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        Button::new("reset-rules", t("Reset"))
                            .disabled(self.filters.is_empty() && self.sort.is_empty())
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.filters.clear();
                                this.sort.clear();
                                this.focus.focus(window, cx);
                                cx.notify();
                            })),
                    )
                    .child(div().flex_1())
                    .child(
                        Button::new("cancel-view", t("Cancel"))
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(DismissEvent))),
                    )
                    .child(
                        Button::new("apply-view", t("Apply"))
                            .style(ButtonStyle::Filled)
                            .on_click(cx.listener(|this, _, window, cx| this.apply(window, cx))),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::super::execution::tests::{sqlite_console, wait};
    use super::*;
    use std::time::Duration;

    fn options() -> TableView {
        TableView {
            filters: vec![TableFilter {
                column: "id".into(),
                operator: FilterOperator::GreaterEqual,
                value: "205".into(),
            }],
            sort: vec![TableSort {
                column: "id".into(),
                descending: true,
            }],
            page_size: 25,
        }
    }

    #[gpui::test]
    async fn server_filters_change_pages_preserve_failed_navigation_and_export_matches(
        cx: &mut gpui::TestAppContext,
    ) {
        let directory = tempfile::tempdir().expect("fixture");
        let (console, cx) = sqlite_console(cx, &directory, database_core::Grant::None).await;
        let ddl = "CREATE TABLE receipts (id INTEGER PRIMARY KEY, city TEXT)";
        let mut statements = vec![ddl.to_owned()];
        for start in [1, 101, 201] {
            let rows = (start..start + 100)
                .map(|index| format!("({index}, 'City {index}')"))
                .collect::<Vec<_>>()
                .join(", ");
            statements.push(format!("INSERT INTO receipts VALUES {rows}"));
        }
        for statement in statements {
            console.update_in(cx, |view, window, cx| {
                view.run_script(statement.clone(), window, cx)
            });
            wait(&console, cx, Some((&statement, "Apply once")));
            wait(&console, cx, None);
            assert!(console.read_with(cx, |view, _| view.error.is_none()));
        }
        console.update_in(cx, |view, window, cx| {
            view.object = Some("receipts".into());
            view.execute(
                Operation::Browse {
                    object: "receipts".into(),
                    offset: 0,
                },
                window,
                cx,
            );
        });
        wait(&console, cx, None);
        let expect = |first: &str, count, cx: &gpui::VisualTestContext| {
            console.read_with(cx, |view, _| {
                let page = view.page.as_ref().expect("rows");
                assert_eq!(page.rows.len(), count, "{:?}", view.error);
                assert_eq!(
                    page.rows.first().and_then(|row| row.first()?.as_deref()),
                    Some(first)
                );
            })
        };
        expect("1", 200, cx);
        console.update_in(cx, |view, window, cx| {
            view.apply_options(options(), window, cx)
        });
        wait(&console, cx, None);
        expect("300", 25, cx);
        console.update_in(cx, |view, window, cx| view.turn_page(true, window, cx));
        wait(&console, cx, None);
        expect("275", 25, cx);
        console.update_in(cx, |view, window, cx| view.switch_object(true, window, cx));
        wait(&console, cx, None);
        console.update_in(cx, |view, window, cx| view.switch_object(false, window, cx));
        wait(&console, cx, None);
        expect("275", 25, cx);
        let original = console.read_with(cx, |view, _| view.page.clone().expect("page"));
        console.update_in(cx, |view, window, cx| {
            let mut invalid = options();
            invalid.sort.push(TableSort {
                column: "not_a_column".into(),
                descending: true,
            });
            view.apply_options(invalid, window, cx);
        });
        wait(&console, cx, None);
        assert!(console.read_with(cx, |view, _| {
            view.error.is_some()
                && view.previous == [0]
                && view
                    .page
                    .as_ref()
                    .is_some_and(|page| Arc::ptr_eq(page, &original))
        }));
        console.update_in(cx, |view, window, cx| {
            view.turn_page(true, window, cx);
            view.stop(window, cx);
        });
        cx.run_until_parked();
        expect("275", 25, cx);
        assert!(console.read_with(cx, |view, _| view.previous == [0]));
        let export_rows = |filename: &str, expected: &str, cx: &mut gpui::VisualTestContext| {
            let path = directory.path().join(filename);
            console.update_in(cx, |view, window, cx| view.test_matching_csv(window, cx));
            cx.run_until_parked();
            assert!(cx.pending_prompt().is_some_and(|(_, message)| {
                message.contains(expected) && message.contains("receipts")
            }));
            cx.simulate_prompt_answer("Choose file…");
            cx.run_until_parked();
            cx.simulate_new_path_selection(|_| Some(path.clone()));
            let deadline = Instant::now() + Duration::from_secs(15);
            while console.read_with(cx, |view, _| view.exporting.is_some()) {
                cx.run_until_parked();
                assert!(Instant::now() < deadline);
                std::thread::yield_now();
            }
            console.read_with(cx, |view, _| {
                assert!(view.error.is_none(), "{:?}", view.error)
            });
            std::fs::read_to_string(path).expect("matching rows file")
        };
        let file = export_rows("matching.csv", "205", cx);
        assert_eq!(file.lines().count(), 97);
        assert_eq!(file.lines().nth(1), Some("300,City 300"));
        assert_eq!(file.lines().last(), Some("205,City 205"));
        console.update_in(cx, |view, window, cx| view.turn_page(false, window, cx));
        wait(&console, cx, None);
        expect("300", 25, cx);
        console.update_in(cx, |view, window, cx| {
            view.apply_options(TableView::default(), window, cx)
        });
        wait(&console, cx, None);
        expect("1", 200, cx);
        console.update_in(cx, |view, window, cx| {
            view.selection = Some(Selection::Cell(0, 1));
            view.edit_cell(window, cx);
            assert!(view.edit.is_some());
            view.selection = Some(Selection::Cell(1, 1));
            view.submit_edit(false, window, cx);
            assert!(view.running.is_none());
            assert_eq!(
                view.error.as_deref(),
                Some(t("Row changed. Refresh before editing again."))
            );
            view.edit = None;
            view.selection = None;
        });
        let query = "SELECT id, city FROM receipts ORDER BY id LIMIT 229 OFFSET 10";
        console.update_in(cx, |view, window, cx| {
            view.run_script(format!("SELECT 1; {query}"), window, cx)
        });
        wait(&console, cx, None);
        expect("11", 200, cx);
        console.update_in(cx, |view, window, cx| {
            view.turn_query_page(true, window, cx);
            view.stop(window, cx);
        });
        wait(&console, cx, None);
        expect("11", 200, cx);
        console.read_with(cx, |view, _| {
            assert_eq!(view.query_offset(), 0);
            assert!(!view.has_previous_query_page());
            assert_eq!(
                view.error.as_deref(),
                Some(ui::t("Page change cancelled. Showing the previous result."))
            );
        });
        console.update_in(cx, |view, window, cx| {
            view.editor
                .update(cx, |editor, cx| editor.set_text("SELECT 7", window, cx));
            view.turn_query_page(true, window, cx);
        });
        wait(&console, cx, None);
        expect("211", 29, cx);
        let file = export_rows("original.csv", "LIMIT 229 OFFSET 10", cx);
        assert_eq!(file.lines().count(), 230);
        assert_eq!(file.lines().nth(1), Some("11,City 11"));
        assert_eq!(file.lines().last(), Some("239,City 239"));
        console.update(cx, |view, cx| {
            assert_eq!(view.query_offset(), 200);
            assert_eq!(view.editor.read(cx).text(cx), "SELECT 7");
            assert_eq!(view.operation, Operation::Query(query.to_owned()));
            view.select_result(0, cx);
            assert_eq!(view.query_offset(), 0);
            view.select_result(1, cx);
            assert_eq!(view.query_offset(), 200);
        });
        console.update_in(cx, |view, window, cx| {
            view.turn_query_page(false, window, cx)
        });
        wait(&console, cx, None);
        expect("11", 200, cx);
    }
}

#[cfg(all(test, target_os = "macos"))]
impl DatabasePanel {
    pub(crate) fn visual_browse(
        panel: &Entity<Self>,
        source: &Source,
        workspace: &Entity<workspace::Workspace>,
        cx: &mut gpui::HeadlessAppContext,
        handle: gpui::AnyWindowHandle,
        output: &std::path::Path,
    ) -> anyhow::Result<()> {
        use crate::search::visual::{capture, click, pump};
        use anyhow::{Context as _, ensure};
        cx.update_window(handle, |_, window, cx| {
            open(
                panel.clone(),
                source.clone(),
                Operation::Browse {
                    object: "orders".into(),
                    offset: 0,
                },
                None,
                window,
                cx,
            )
        })?;
        pump(cx, |cx| {
            workspace
                .read(cx)
                .active_item_as::<Console>(cx)
                .is_some_and(|view| {
                    let view = view.read(cx);
                    view.object.as_deref() == Some("orders")
                        && view.running.is_none()
                        && view.source == *source
                })
        })?;
        let view = workspace
            .read_with(&*cx, |workspace, cx| {
                workspace.active_item_as::<Console>(cx)
            })
            .context("Missing table")?;
        cx.update_window(handle, |_, window, cx| {
            view.update(cx, |view, cx| view.show_conditions(Some(2), window, cx))
        })?;
        cx.run_until_parked();
        let dialog = workspace
            .read_with(&*cx, |workspace, cx| {
                workspace.active_modal::<Conditions>(cx)
            })
            .context("Missing conditions")?;
        cx.update_window(handle, |_, window, cx| {
            dialog.update(cx, |view, cx| {
                let filter = view.filters.first_mut().context("Missing condition")?;
                filter.operator = FilterOperator::GreaterEqual;
                filter
                    .input
                    .update(cx, |editor, cx| editor.set_text("220.00", window, cx));
                view.filters.push(Rule::new(
                    TableFilter {
                        column: "customer_id".into(),
                        operator: FilterOperator::IsNotNull,
                        value: String::new(),
                    },
                    window,
                    cx,
                ));
                view.sort.push(TableSort {
                    column: "total".into(),
                    descending: true,
                });
                cx.notify();
                anyhow::Ok(())
            })
        })??;
        capture(cx, handle, output, "sql-filters")?;
        cx.update_window(handle, |_, window, cx| {
            dialog.update(cx, |view, cx| view.apply(window, cx))
        })?;
        pump(cx, |cx| view.read(cx).running.is_none())?;
        view.read_with(&*cx, |view, _| {
            let page = view.page.as_ref().context("Missing filtered result")?;
            ensure!(
                view.error.is_none() && page.table_view.is_some() && page.rows.len() > 25,
                "Missing filters {:?}",
                view.error
            );
            ensure!(
                page.rows
                    .iter()
                    .all(|row| row.get(1).is_some_and(Option::is_some)
                        && row
                            .get(2)
                            .and_then(|value| value.as_deref()?.parse::<f64>().ok())
                            .is_some_and(|value| value >= 220.)),
                "Wrong data"
            );
            anyhow::Ok(())
        })?;
        capture(cx, handle, output, "sql-filtered")?;
        Console::visual_page_search(&view, cx, handle, output)?;
        cx.update_window(handle, |_, window, cx| {
            view.update(cx, |view, cx| {
                let mut options = view
                    .page
                    .as_ref()
                    .and_then(|page| page.table_view.clone())
                    .expect("applied filters");
                options.page_size = 25;
                view.apply_options(options, window, cx);
            })
        })?;
        pump(cx, |cx| view.read(cx).running.is_none())?;
        cx.update_window(handle, |_, window, cx| {
            view.update(cx, |view, cx| view.turn_page(true, window, cx))
        })?;
        pump(cx, |cx| view.read(cx).running.is_none())?;
        ensure!(
            view.read_with(&*cx, |view, _| matches!(
                view.operation,
                Operation::Browse { offset: 25, .. }
            )),
            "Cursor did not advance"
        );
        capture(cx, handle, output, "sql-next-page")?;
        click(cx, handle, 526., 118., gpui::MouseButton::Right)?;
        capture(cx, handle, output, "sql-grid-actions")?;
        click(cx, handle, 824., 131., gpui::MouseButton::Left)?;
        cx.update_window(handle, |_, window, cx| {
            view.update(cx, |view, cx| {
                view.grid_only = false;
                let text =
                    "SELECT id, customer_id, total FROM orders ORDER BY id LIMIT 220 OFFSET 5;";
                view.editor
                    .update(cx, |editor, cx| editor.set_text(text, window, cx));
                view.run(false, false, window, cx);
            });
        })?;
        pump(cx, |cx| view.read(cx).running.is_none())?;
        cx.update_window(handle, |_, window, cx| {
            view.update(cx, |view, cx| view.turn_query_page(true, window, cx));
        })?;
        pump(cx, |cx| view.read(cx).running.is_none())?;
        view.read_with(&*cx, |view, _| {
            ensure!(
                view.query_offset() == 200
                    && view
                        .page
                        .as_ref()
                        .is_some_and(|page| page.rows.len() == 20 && page.next.is_none()),
                "Expected last 20 query rows, got {:?}",
                view.error
            );
            anyhow::Ok(())
        })?;
        capture(cx, handle, output, "sql-query-next-page")?;
        cx.update_window(handle, |_, window, cx| {
            view.update(cx, |view, cx| view.switch_object(false, window, cx));
        })?;
        pump(cx, |cx| view.read(cx).running.is_none())?;
        view.read_with(&*cx, |view, cx| {
            ensure!(
                matches!(view.operation, Operation::Browse { offset: 25, .. })
                    && view
                        .page
                        .as_ref()
                        .is_some_and(|page| page.table_view.as_ref().is_some_and(
                            |options| options.filters.len() == 2 && options.sort.len() == 1
                        ))
                    && view.editor.read(cx).text(cx).contains("LIMIT 220 OFFSET 5"),
                "Returning to the table lost the page, conditions or draft"
            );
            ensure!(view.can_edit(), "Decimal order grid should be editable");
            anyhow::Ok(())
        })?;
        cx.update_window(handle, |_, window, cx| {
            view.update(cx, |view, cx| {
                view.grid_only = true;
                view.selection = Some(Selection::Cell(0, 2));
                view.edit_cell(window, cx);
            });
        })?;
        capture(cx, handle, output, "sql-decimal-edit")?;
        cx.update_window(handle, |_, _, cx| {
            view.update(cx, |view, cx| {
                view.edit = None;
                cx.notify();
            })
        })?;
        Ok(())
    }
}
