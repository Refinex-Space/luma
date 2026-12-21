use super::{State, editor_source};
use editor::actions::{SelectSpringLanguageServer, ShowSpringEndpoints};
use gpui::{
    ClickEvent, Entity, EventEmitter, FocusHandle, Focusable, FontWeight, KeyDownEvent, Modifiers,
    ScrollHandle, ScrollStrategy, Task, UniformListScrollHandle, WeakEntity, canvas, uniform_list,
};
use project::{
    Event, Project, WorktreeId,
    spring::{
        beans::Location,
        endpoints::{Endpoint, EndpointIndex, Filter, Origin, Parameter},
    },
    trusted_worktrees::{TrustedWorktrees, TrustedWorktreesEvent},
};
use std::{collections::BTreeSet, ops::Range, sync::Arc};
use ui::{ContextMenu, ListItem, PopoverMenu, Tooltip, WithScrollbar, prelude::*};
use ui_input::{ErasedEditorEvent, InputField};
use util::ResultExt as _;
use workspace::{Item, Workspace};

pub(super) fn init(cx: &mut App) {
    cx.observe_new(|workspace: &mut Workspace, _, _| {
        workspace.register_action(|workspace, _: &ShowSpringEndpoints, window, cx| {
            let project = workspace.project().clone();
            let (tree, source) =
                if let Some(active) = workspace.active_item_as::<EndpointExplorer>(cx) {
                    (active.read(cx).tree, None)
                } else if let Some((tree, source)) = editor_source(workspace, cx) {
                    (Some(tree), Some(source))
                } else {
                    let mut trees = project.read(cx).visible_worktrees(cx);
                    let first = trees.next().map(|tree| tree.read(cx).id());
                    (first.filter(|_| trees.next().is_none()), None)
                };
            if let Some(item) = workspace.item_of_type::<EndpointExplorer>(cx) {
                item.update(cx, |this, cx| this.show(tree, source, window, cx));
                workspace.activate_item(&item, true, true, window, cx);
            } else {
                let handle = cx.weak_entity();
                let item = cx.new(|cx| {
                    let mut item = EndpointExplorer::new(handle, project, window, cx);
                    item.show(tree, source, window, cx);
                    item
                });
                workspace.add_item_to_active_pane(Box::new(item), None, true, window, cx);
            }
        });
    })
    .detach();
}

#[derive(Clone)]
struct Source {
    location: Location,
    path: Option<String>,
}

#[derive(Clone, Default)]
struct Search {
    query: String,
    method: Option<String>,
    filter: Filter,
    scope: Option<Location>,
}

fn same_handler(left: &Endpoint, right: &Endpoint) -> bool {
    left.location == right.location
        && left.controller == right.controller
        && left.method == right.method
        && left.module == right.module
}

impl Search {
    fn active(&self) -> bool {
        !self.query.is_empty()
            || self.method.is_some()
            || self.filter != Filter::All
            || self.scope.is_some()
    }

    fn run(
        self,
        index: &EndpointIndex,
        source: Option<Source>,
        preferred: Option<usize>,
    ) -> (Vec<usize>, Option<usize>, Option<Location>) {
        let mut matches = index.search(self.query.trim(), self.method.as_deref(), self.filter);
        let mut scope = self.scope;
        let hits = |location: &Location| index.at(&location.path, location.range.start);
        let target = source.as_ref().and_then(|source| {
            let ids = hits(&source.location);
            let first = index.endpoints.get(*ids.first()?)?;
            // A controller or shared interface can cover several handlers. Keep all
            // candidates visible without treating one as the user's selection.
            if ids.iter().any(|id| {
                index
                    .endpoints
                    .get(*id)
                    .is_some_and(|other| !same_handler(first, other))
            }) {
                scope = Some(source.location.clone());
                return None;
            }
            ids.into_iter().find(|id| {
                source.path.as_ref().is_none_or(|path| {
                    index
                        .endpoints
                        .get(*id)
                        .is_some_and(|endpoint| endpoint.path == *path)
                })
            })
        });
        if let Some(location) = &scope {
            let ids = hits(location).into_iter().collect::<BTreeSet<_>>();
            matches.retain(|id| ids.contains(id));
        }
        let row_for = |id| matches.iter().position(|candidate| *candidate == id);
        let row = if source.is_some() {
            target.and_then(row_for)
        } else {
            preferred
                .and_then(row_for)
                .or_else(|| (!matches.is_empty()).then_some(0))
        };
        (matches, row, scope)
    }
}

struct EndpointExplorer {
    workspace: WeakEntity<Workspace>,
    project: Entity<Project>,
    tree: Option<WorktreeId>,
    source: Option<Source>,
    state: State,
    index: Option<Arc<EndpointIndex>>,
    loading: Option<Task<()>>,
    searching: Option<Task<()>>,
    navigation: Option<Task<()>>,
    generation: u64,
    open_failed: bool,
    focus: FocusHandle,
    search_field: Entity<InputField>,
    search: Search,
    matches: Vec<usize>,
    selected_row: Option<usize>,
    other_paths: Vec<usize>,
    conflict_offset: usize,
    path_offset: usize,
    list_scroll: UniformListScrollHandle,
    detail_scroll: ScrollHandle,
    compact: bool,
    #[cfg(any(test, feature = "test-support"))]
    synthetic: bool,
}

impl EndpointExplorer {
    fn new(
        workspace: WeakEntity<Workspace>,
        project: Entity<Project>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        cx.observe(&project, |this, _, cx| this.sync(cx)).detach();
        cx.subscribe(&project, |this, _, event, cx| match event {
            Event::WorktreeRemoved(id) if Some(*id) == this.tree => {
                this.tree = None;
                this.invalidate(cx);
            }
            Event::Closed | Event::RemoteIdChanged(_) => {
                this.tree = None;
                this.invalidate(cx);
            }
            Event::BufferEdited { .. } => this.sync(cx),
            Event::WorktreeAdded(_)
            | Event::WorktreeRemoved(_)
            | Event::WorktreePathsChanged { .. } => {
                this.sync(cx);
                cx.notify();
            }
            _ => {}
        })
        .detach();
        if let Some(trust) = TrustedWorktrees::try_get_global(cx) {
            let store = project.read(cx).worktree_store().downgrade();
            cx.subscribe(&trust, move |this, _, event, cx| match event {
                TrustedWorktreesEvent::Restricted(changed, _)
                | TrustedWorktreesEvent::Trusted(changed, _)
                    if *changed == store =>
                {
                    this.sync(cx)
                }
                _ => {}
            })
            .detach();
        }
        let search_field = cx.new(|cx| {
            InputField::new(window, cx, ui::t("Search controller, HTTP method or URL…"))
                .start_icon(IconName::MagnifyingGlass)
                .tab_index(0)
        });
        let owner = cx.weak_entity();
        search_field
            .read(cx)
            .editor()
            .clone()
            .subscribe(
                Box::new(move |event, _, cx| {
                    if event == ErasedEditorEvent::BufferEdited {
                        owner
                            .update(cx, |this, cx| {
                                let query = this.search_field.read(cx).text(cx);
                                if this.search.query != query {
                                    this.search.query = query;
                                    this.refilter(cx);
                                }
                            })
                            .log_err();
                    }
                }),
                window,
                cx,
            )
            .detach();
        Self {
            workspace,
            project,
            tree: None,
            source: None,
            state: State::Stale,
            index: None,
            loading: None,
            searching: None,
            navigation: None,
            generation: 0,
            open_failed: false,
            focus: cx.focus_handle(),
            search_field,
            search: Search::default(),
            matches: Vec::new(),
            selected_row: None,
            other_paths: Vec::new(),
            conflict_offset: 0,
            path_offset: 0,
            list_scroll: UniformListScrollHandle::new(),
            detail_scroll: ScrollHandle::new(),
            compact: false,
            #[cfg(any(test, feature = "test-support"))]
            synthetic: false,
        }
    }

    fn show(
        &mut self,
        tree: Option<WorktreeId>,
        source: Option<Location>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if source.is_some() || tree != self.tree {
            self.clear_search(window, cx);
            self.source = source.map(|location| Source {
                location,
                path: None,
            });
        } else {
            self.remember_selection();
        }
        self.tree = tree;
        self.reload(cx);
    }

    fn clear_search(&mut self, window: &mut Window, cx: &mut App) {
        self.search = Search::default();
        self.search_field
            .read(cx)
            .editor()
            .clone()
            .clear(window, cx);
    }

    fn selected(&self) -> Option<usize> {
        self.matches.get(self.selected_row?).copied()
    }

    fn endpoint(&self) -> Option<&Endpoint> {
        self.index.as_ref()?.endpoints.get(self.selected()?)
    }

    fn remember_selection(&mut self) {
        if let Some(endpoint) = self.endpoint() {
            self.source = Some(Source {
                location: endpoint.location.clone(),
                path: Some(endpoint.path.clone()),
            });
        }
    }

    fn state(&self, cx: &App) -> State {
        let project = self.project.read(cx);
        if let Some(tree) = self.tree
            && let Some(trust) = TrustedWorktrees::try_get_global(cx)
            && trust
                .read(cx)
                .restricted_worktrees(&project.worktree_store(), cx)
                .iter()
                .any(|(id, _)| *id == tree)
        {
            return State::Message(ui::t("Trust this worktree to explore Spring endpoints"));
        }
        State::read(project, self.tree, cx)
    }

    fn is_current(&self, cx: &App) -> bool {
        #[cfg(any(test, feature = "test-support"))]
        if self.synthetic {
            return true;
        }
        self.state.matches(&self.state(cx))
    }

    fn sync(&mut self, cx: &mut Context<Self>) {
        if self.tree.is_some() && !self.is_current(cx) {
            self.remember_selection();
            self.reload(cx);
        }
    }

    fn cancel_selection(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.navigation = None;
        self.open_failed = false;
        self.selected_row = None;
        self.other_paths.clear();
        self.conflict_offset = 0;
        self.path_offset = 0;
    }

    fn invalidate(&mut self, cx: &mut Context<Self>) {
        self.cancel_selection();
        self.loading = None;
        self.searching = None;
        self.index = None;
        self.matches.clear();
        self.state = State::Stale;
        if self.tree.is_none() {
            self.source = None;
            self.search.scope = None;
        }
        #[cfg(any(test, feature = "test-support"))]
        {
            self.synthetic = false;
        }
        cx.notify();
    }

    fn reload(&mut self, cx: &mut Context<Self>) {
        self.invalidate(cx);
        self.state = self.state(cx);
        let (Some(tree), State::Indexed(index, _)) = (self.tree, &self.state) else {
            return;
        };
        let current = index.clone();
        let generation = self.generation;
        let task = self
            .project
            .update(cx, |project, cx| project.spring_endpoints(tree, cx));
        self.loading = Some(cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                if this.generation != generation {
                    return;
                }
                this.loading = None;
                if !this.is_current(cx) {
                    this.sync(cx);
                    return;
                }
                match result {
                    Ok(index) if Arc::ptr_eq(&index.index, &current) => {
                        this.index = Some(index);
                        this.search(None, cx);
                    }
                    _ => cx.notify(),
                }
            })
            .log_err();
        }));
    }

    fn refilter(&mut self, cx: &mut Context<Self>) {
        self.source = None;
        self.search(None, cx);
    }

    fn search(&mut self, preferred: Option<usize>, cx: &mut Context<Self>) {
        cx.notify();
        let Some(index) = self.index.clone() else {
            return;
        };
        let preferred = preferred.or_else(|| self.selected());
        let search = self.search.clone();
        let source = self.source.clone();
        self.cancel_selection();
        self.matches.clear();
        let generation = self.generation;
        let task = cx.background_spawn(async move { search.run(&index, source, preferred) });
        self.searching = Some(cx.spawn(async move |this, cx| {
            let (matches, row, scope) = task.await;
            this.update(cx, |this, cx| {
                if this.generation != generation {
                    return;
                }
                this.searching = None;
                if !this.is_current(cx) {
                    this.sync(cx);
                    return;
                }
                this.source = None;
                this.search.scope = scope;
                this.matches = matches;
                if let Some(row) = row {
                    this.select_row(row, cx);
                } else {
                    this.list_scroll.scroll_to_item(0, ScrollStrategy::Nearest);
                    cx.notify();
                }
            })
            .log_err();
        }));
    }

    fn select_row(&mut self, row: usize, cx: &mut Context<Self>) {
        let Some(&id) = self.matches.get(row) else {
            return;
        };
        self.cancel_selection();
        self.selected_row = Some(row);
        if let Some(index) = &self.index
            && let Some(endpoint) = index.endpoints.get(id)
        {
            self.other_paths = index
                .at(&endpoint.location.path, endpoint.location.range.start)
                .into_iter()
                .filter(|other| {
                    *other != id
                        && index.endpoints.get(*other).is_some_and(|other| {
                            same_handler(endpoint, other) && endpoint.path != other.path
                        })
                })
                .collect();
        }
        self.detail_scroll.set_offset(Default::default());
        self.list_scroll
            .scroll_to_item(row, ScrollStrategy::Nearest);
        cx.notify();
    }

    fn reveal(&mut self, id: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.focus.focus(window, cx);
        if let Some(row) = self.matches.iter().position(|candidate| *candidate == id) {
            self.select_row(row, cx);
        } else {
            self.clear_search(window, cx);
            self.search(Some(id), cx);
        }
    }

    fn open(&mut self, location: Location, window: &mut Window, cx: &mut Context<Self>) {
        #[cfg(any(test, feature = "test-support"))]
        if self.synthetic {
            return;
        }
        if !self.is_current(cx) {
            self.sync(cx);
            return;
        }
        let (Some(tree), Some(index)) = (self.tree, &self.index) else {
            return;
        };
        let task = self.project.update(cx, |project, cx| {
            project.open_spring_location(tree, index.index.revision, &index.index, location, cx)
        });
        self.navigate(task, window, cx);
    }

    fn navigate(
        &mut self,
        task: Task<anyhow::Result<project::Location>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let generation = self.generation;
        self.open_failed = false;
        self.navigation = Some(cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            cx.update(|window, cx| {
                // Switching tabs synchronously deactivates this item; release its borrow first.
                let target = this
                    .update(cx, |this, cx| {
                        if this.generation != generation {
                            return None;
                        }
                        this.navigation = None;
                        cx.notify();
                        if !this.is_current(cx) {
                            this.sync(cx);
                            return None;
                        }
                        let (Ok(location), Some(workspace)) = (result, this.workspace.upgrade())
                        else {
                            this.open_failed = true;
                            return None;
                        };
                        Some((workspace, location))
                    })
                    .log_err()
                    .flatten();
                if let Some((workspace, location)) = target {
                    super::navigate(workspace, location, false, window, cx);
                }
            })
            .log_err();
        }));
        cx.notify();
    }
}

fn filter_label(filter: Filter) -> &'static str {
    match filter {
        Filter::All => ui::t("All endpoints"),
        Filter::Conflicts => ui::t("Potential conflicts"),
        Filter::Uncertain => ui::t("Uncertain"),
        Filter::Inherited => ui::t("Inherited mappings"),
        Filter::Functional => ui::t("Functional routes"),
    }
}

fn origin_label(origin: Origin) -> &'static str {
    match origin {
        Origin::Direct => ui::t("Direct annotation"),
        Origin::Composed => ui::t("Composed annotation"),
        Origin::Inherited => ui::t("Inherited mapping"),
        Origin::Functional => ui::t("Functional route"),
        Origin::Indexed => ui::t("Spring Tools index"),
    }
}

fn methods(endpoint: &Endpoint) -> String {
    if endpoint.methods.is_empty() {
        "ANY".into()
    } else {
        endpoint.methods.join(" · ")
    }
}

fn method_label(endpoint: &Endpoint, short: bool, cx: &App) -> Label {
    let first = endpoint
        .methods
        .first()
        .map(String::as_str)
        .unwrap_or("ANY");
    let color = match first {
        "GET" => Color::Success,
        "POST" => Color::Accent,
        "PATCH" | "PUT" => Color::Warning,
        "DELETE" => Color::Error,
        _ => Color::Muted,
    };
    let label = if short && endpoint.methods.len() > 1 {
        format!("{} +{}", first, endpoint.methods.len() - 1)
    } else {
        methods(endpoint)
    };
    Label::new(label)
        .buffer_font(cx)
        .weight(FontWeight::BOLD)
        .color(color)
        .when(short, |label| label.size(LabelSize::Small).truncate())
}

fn sublabel(text: impl Into<SharedString>) -> Label {
    Label::new(text)
        .size(LabelSize::Small)
        .color(Color::Muted)
        .truncate()
}

fn icon_button(id: &'static str, icon: IconName, label: &'static str) -> IconButton {
    IconButton::new(id, icon)
        .aria_label(label)
        .tooltip(Tooltip::text(label))
        .tab_index(0_isize)
}

fn handler(endpoint: &Endpoint) -> String {
    let controller = endpoint
        .controller
        .rsplit('.')
        .next()
        .unwrap_or(&endpoint.controller);
    format!("{}.{}", controller, endpoint.method)
}

fn route_label(endpoint: &Endpoint) -> String {
    let mut facts = vec![origin_label(endpoint.origin)];
    if endpoint.uncertain {
        facts.push(ui::t("Incomplete mapping evidence"));
    }
    if !endpoint.conflicts.is_empty() {
        facts.push(ui::t("Potential conflicts"));
    }
    if endpoint.test {
        facts.push(ui::t("Test sources"));
    }
    format!(
        "{} {}\n{}.{} · {}\n{}",
        methods(endpoint),
        endpoint.path,
        endpoint.controller,
        endpoint.method,
        endpoint.module,
        facts.join(" · ")
    )
}

impl EndpointExplorer {
    fn current_click(
        &self,
        cx: &Context<Self>,
        on_click: impl Fn(&mut Self, &ClickEvent, &mut Window, &mut Context<Self>) + 'static,
    ) -> impl Fn(&ClickEvent, &mut Window, &mut App) + 'static {
        let generation = self.generation;
        cx.listener(move |this, event, window, cx| {
            if this.generation == generation && this.is_current(cx) {
                on_click(this, event, window, cx);
            } else {
                this.sync(cx);
            }
        })
    }

    fn menu<T: Clone + PartialEq + 'static>(
        id: &'static str,
        icon: IconName,
        current: T,
        options: Vec<(T, String)>,
        on_change: fn(&mut Self, T, &mut Window, &mut Context<Self>),
        cx: &Context<Self>,
    ) -> PopoverMenu<ContextMenu> {
        let name = options
            .iter()
            .find(|(value, _)| *value == current)
            .map(|(_, name)| name.clone())
            .unwrap_or_else(|| ui::t("Choose worktree").to_owned());
        let owner = cx.weak_entity();
        PopoverMenu::new(id)
            .trigger_with_tooltip(
                Button::new((id, 0usize), name.clone())
                    .start_icon(Icon::new(icon).size(IconSize::Small).color(Color::Muted))
                    .end_icon(Icon::new(IconName::ChevronDown).size(IconSize::XSmall))
                    .label_size(LabelSize::Small)
                    .tab_index(0_isize)
                    .truncate(true)
                    .disabled(options.is_empty()),
                Tooltip::text(name),
            )
            .menu(move |window, cx| {
                Some(ContextMenu::build(window, cx, |mut menu, _, _| {
                    for (value, name) in &options {
                        let owner = owner.clone();
                        let value = value.clone();
                        menu = menu.toggleable_entry(
                            name.clone(),
                            value == current,
                            IconPosition::End,
                            None,
                            move |window, cx| {
                                owner
                                    .update(cx, |this, cx| {
                                        on_change(this, value.clone(), window, cx);
                                    })
                                    .log_err();
                            },
                        );
                    }
                    menu
                }))
            })
    }

    fn toolbar(&self, cx: &Context<Self>) -> Div {
        let trees = self
            .project
            .read(cx)
            .visible_worktrees(cx)
            .map(|tree| {
                let tree = tree.read(cx);
                (Some(tree.id()), tree.root_name().to_string())
            })
            .collect();
        let partial = matches!(self.state, State::Indexed(_, true))
            || self.index.as_ref().is_some_and(|index| index.omitted > 0);
        let limited = self.index.as_ref().is_some_and(|index| index.limited);
        v_flex().flex_none().w_full().min_w_0()
            .border_b_1().border_color(cx.theme().colors().border)
            .child(
                h_flex().w_full().min_w_0().gap_2().px_2().py_1().flex_wrap()
                    .child(
                        div().min_w_0().max_w(rems(16.)).overflow_hidden().child(
                            Self::menu("endpoint-worktrees", IconName::Folder, self.tree, trees,
                                |this, tree, window, cx| this.show(tree, None, window, cx), cx),
                        ),
                    )
                    .child(
                        div().id("endpoint-static").tooltip(Tooltip::text(
                            ui::t("Source analysis only. Runtime registrations are not included."),
                        )).child(sublabel(ui::t("Static mappings"))),
                    )
                    .when(partial, |row| row.child(sublabel(ui::t("Partial Spring index")).color(Color::Warning)))
                    .when(self.open_failed, |row| row.child(sublabel(ui::t("Could not open Spring source")).color(Color::Error)))
                    .when(self.navigation.is_some(), |row| row.child(sublabel(ui::t("Opening Spring source…"))))
                    .child(div().flex_1())
                    .when(self.search.scope.is_some(), |row| row.child(
                        Button::new("endpoint-unpin", ui::t("At cursor"))
                            .start_icon(Icon::new(IconName::Crosshair).size(IconSize::Small))
                            .end_icon(Icon::new(IconName::Close).size(IconSize::XSmall))
                            .label_size(LabelSize::Small)
                            .tab_index(0_isize)
                            .toggle_state(true)
                            .aria_label(ui::t("Remove cursor filter"))
                            .tooltip(Tooltip::text(ui::t("Remove cursor filter")))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.search.scope = None;
                                this.refilter(cx);
                            })),
                    ))
                    .child(
                        icon_button("endpoint-refresh", IconName::RotateCw, ui::t("Refresh"))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.remember_selection();
                                this.reload(cx);
                            })),
                    ),
            )
            .when(limited, |root| root.child(
                h_flex().w_full().min_w_0().gap_2().px_3().pb_1()
                    .child(Icon::new(IconName::Warning).size(IconSize::Small).color(Color::Warning))
                    .child(Label::new(ui::t("Spring Tools index only. Inherited mappings or request conditions may be incomplete."))
                        .size(LabelSize::Small).color(Color::Warning).flex_1())
                    .child(Button::new("endpoint-retry", ui::t("Retry")).tab_index(0_isize)
                        .label_size(LabelSize::Small)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.remember_selection();
                            this.reload(cx);
                        }))),
            ))
    }

    fn filters(&self, cx: &Context<Self>) -> Div {
        let methods = [
            "GET", "POST", "PUT", "PATCH", "DELETE", "HEAD", "OPTIONS", "TRACE", "ANY",
        ];
        let methods = std::iter::once((None, ui::t("All methods").to_owned()))
            .chain(
                methods
                    .into_iter()
                    .map(|method| (Some(method.to_owned()), method.to_owned())),
            )
            .collect();
        let filters = [
            Filter::All,
            Filter::Conflicts,
            Filter::Uncertain,
            Filter::Inherited,
            Filter::Functional,
        ]
        .into_iter()
        .map(|filter| (filter, filter_label(filter).to_owned()))
        .collect();
        let count = self.index.as_ref().map_or(0, |index| index.endpoints.len());
        h_flex()
            .gap_1()
            .w_full()
            .min_w_0()
            .flex_wrap()
            .child(Self::menu(
                "endpoint-methods",
                IconName::ArrowRightLeft,
                self.search.method.clone(),
                methods,
                |this, method, _, cx| {
                    this.search.method = method;
                    this.refilter(cx);
                },
                cx,
            ))
            .child(Self::menu(
                "endpoint-filters",
                IconName::Filter,
                self.search.filter,
                filters,
                |this, filter, _, cx| {
                    this.search.filter = filter;
                    this.refilter(cx);
                },
                cx,
            ))
            .child(div().flex_1())
            .when(self.search.active(), |row| {
                row.child(
                    icon_button("endpoint-reset", IconName::Close, ui::t("Clear filters"))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.clear_search(window, cx);
                            this.refilter(cx);
                        })),
                )
            })
            .child(sublabel(format!("{} / {count}", self.matches.len())))
    }

    fn list_item(&self, row: usize, window: &Window, cx: &Context<Self>) -> Option<ListItem> {
        let id = *self.matches.get(row)?;
        let endpoint = self.index.as_ref()?.endpoints.get(id)?;
        let selected = Some(row) == self.selected_row;
        let label = route_label(endpoint);
        let source = endpoint.location.clone();
        Some(
            ListItem::new(("endpoint", id))
                .inset(true)
                .rounded()
                .height(rems(3.25))
                .aria_role(gpui::Role::Button)
                .aria_label(label.clone())
                .aria_keyshortcuts("Enter Shift+Enter")
                .tooltip(Tooltip::text(label))
                .toggle_state(selected)
                .when(selected && self.focus.is_focused(window), |entry| {
                    entry.aria_active_descendant()
                })
                .start_slot(
                    div()
                        .w(rems(4.1))
                        .flex_none()
                        .child(method_label(endpoint, true, cx)),
                )
                .child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .overflow_hidden()
                        .child(
                            Label::new(endpoint.path.clone())
                                .buffer_font(cx)
                                .weight(FontWeight::MEDIUM)
                                .truncate(),
                        )
                        .child(sublabel(handler(endpoint))),
                )
                .when(
                    !endpoint.conflicts.is_empty() || endpoint.uncertain,
                    |entry| {
                        let icon = if endpoint.conflicts.is_empty() {
                            IconName::CircleHelp
                        } else {
                            IconName::Warning
                        };
                        entry.end_slot(Icon::new(icon).size(IconSize::Small).color(Color::Warning))
                    },
                )
                .on_click(self.current_click(cx, move |this, event, window, cx| {
                    this.focus.focus(window, cx);
                    if event.click_count() == 2 {
                        this.open(source.clone(), window, cx);
                    } else if !selected {
                        this.select_row(row, cx);
                    }
                })),
        )
    }

    fn sidebar(&self, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let list = uniform_list(
            "spring-endpoint-list",
            self.matches.len(),
            cx.processor(|this, range: Range<usize>, window, cx| {
                range
                    .filter_map(|row| this.list_item(row, window, cx))
                    .collect::<Vec<_>>()
            }),
        )
        .track_scroll(&self.list_scroll)
        .size_full();
        v_flex()
            .flex_shrink_0()
            .min_w_0()
            .min_h_0()
            .when(self.compact, |panel| {
                panel
                    .w_full()
                    .h(gpui::relative(0.34))
                    .min_h(rems(10.))
                    .max_h(rems(17.))
                    .border_b_1()
            })
            .when(!self.compact, |panel| {
                panel.h_full().w(rems(25.)).border_r_1()
            })
            .border_color(cx.theme().colors().border)
            .bg(cx.theme().colors().panel_background)
            .child(
                v_flex()
                    .px_2()
                    .py_2()
                    .gap_1()
                    .flex_none()
                    .child(self.search_field.clone())
                    .child(self.filters(cx)),
            )
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .px_1()
                    .child(list)
                    .vertical_scrollbar_for(&self.list_scroll, window, cx),
            )
    }
}

fn section(title: &'static str, cx: &App) -> Div {
    v_flex().min_w_0().w_full().mt_2().gap_1().child(
        h_flex()
            .gap_2()
            .h_7()
            .w_full()
            .border_b_1()
            .border_color(cx.theme().colors().border_variant)
            .child(
                Label::new(title)
                    .weight(FontWeight::MEDIUM)
                    .size(LabelSize::Small),
            ),
    )
}

fn fact(label: &'static str, value: String, cx: &App) -> Div {
    h_flex()
        .min_w_0()
        .w_full()
        .gap_2()
        .min_h(rems(1.65))
        .child(div().w(rems(8.5)).flex_none().child(sublabel(label)))
        .child(
            div()
                .min_w_0()
                .flex_1()
                .id(label)
                .tooltip(Tooltip::text(value.clone()))
                .child(
                    Label::new(value)
                        .buffer_font(cx)
                        .size(LabelSize::Small)
                        .truncate(),
                ),
        )
}

fn file_line(location: &Location) -> String {
    let file = location
        .path
        .file_name()
        .unwrap_or_default()
        .to_string_lossy();
    format!("{file}:{}", location.range.start.line.saturating_add(1))
}

#[derive(Clone, Copy)]
enum Group {
    Conflicts,
    Paths,
}

impl EndpointExplorer {
    fn source_row(
        &self,
        id: &'static str,
        label: &'static str,
        value: &str,
        location: &Location,
        cx: &Context<Self>,
    ) -> Div {
        let file = file_line(location);
        let tooltip = format!("{label} · {value}\n{file}");
        let location = location.clone();
        h_flex()
            .gap_2()
            .min_w_0()
            .w_full()
            .flex_wrap()
            .child(div().w(rems(8.5)).flex_none().child(sublabel(label)))
            .child(
                div()
                    .id((id, 0usize))
                    .min_w_0()
                    .flex_1()
                    .tooltip(Tooltip::text(tooltip.clone()))
                    .child(
                        Label::new(value.to_owned())
                            .size(LabelSize::Small)
                            .truncate(),
                    ),
            )
            .child(
                Button::new(id, file)
                    .start_icon(
                        Icon::new(IconName::FileCode)
                            .size(IconSize::Small)
                            .color(Color::Muted),
                    )
                    .label_size(LabelSize::Small)
                    .color(Color::Accent)
                    .aria_label(tooltip.clone())
                    .tooltip(Tooltip::text(tooltip))
                    .tab_index(0_isize)
                    .truncate(true)
                    .on_click(self.current_click(cx, move |this, _, window, cx| {
                        this.open(location.clone(), window, cx);
                    })),
            )
    }

    fn parameter_row(&self, position: usize, parameter: &Parameter, cx: &Context<Self>) -> Div {
        let annotation = format!("@{}", parameter.kind.trim_start_matches('@'));
        let ty = parameter.ty.as_deref().unwrap_or(ui::t("Unknown"));
        let name = if parameter.name.is_empty() {
            ui::t("Unknown")
        } else {
            &parameter.name
        };
        let required = if parameter.required {
            ui::t("Required")
        } else {
            ui::t("Optional")
        };
        let summary = format!("{annotation} · {ty} {name} · {required}");
        h_flex()
            .min_w_0()
            .w_full()
            .gap_2()
            .min_h(rems(1.8))
            .flex_wrap()
            .child(div().w(rems(8.5)).flex_none().child(sublabel(annotation)))
            .child(
                h_flex()
                    .id(("endpoint-parameter", position))
                    .gap_2()
                    .flex_1()
                    .min_w_0()
                    .tooltip(Tooltip::text(summary.clone()))
                    .child(
                        Label::new(name.to_owned())
                            .buffer_font(cx)
                            .size(LabelSize::Small)
                            .weight(FontWeight::MEDIUM)
                            .truncate(),
                    )
                    .child(sublabel(ty.to_owned()).buffer_font(cx)),
            )
            .child(sublabel(required))
            .when_some(parameter.location.clone(), |row, location| {
                let tooltip = format!(
                    "{} · {}\n{summary}",
                    ui::t("Go to parameter"),
                    file_line(&location)
                );
                row.child(
                    IconButton::new(
                        ("endpoint-parameter-source", position),
                        IconName::ArrowUpRight,
                    )
                    .icon_color(Color::Accent)
                    .icon_size(IconSize::Small)
                    .tab_index(0_isize)
                    .aria_label(tooltip.clone())
                    .tooltip(Tooltip::text(tooltip))
                    .on_click(
                        self.current_click(cx, move |this, _, window, cx| {
                            this.open(location.clone(), window, cx)
                        }),
                    ),
                )
            })
    }

    fn links(
        &self,
        index: &EndpointIndex,
        group: Group,
        entries: &[usize],
        cx: &Context<Self>,
    ) -> Div {
        const PAGE: usize = 6;
        let (id, title, color, offset) = match group {
            Group::Conflicts => (
                "endpoint-conflict",
                ui::t("Potential conflicts"),
                Color::Warning,
                self.conflict_offset,
            ),
            Group::Paths => (
                "endpoint-path",
                ui::t("Other paths"),
                Color::Default,
                self.path_offset,
            ),
        };
        let total = entries.len();
        let end = (offset + PAGE).min(total);
        let count = if total > PAGE {
            format!("{}–{end} / {total}", offset + 1)
        } else {
            total.to_string()
        };
        let page_button = |next: bool| {
            let (icon, label, disabled) = if next {
                (IconName::ChevronRight, ui::t("Next page"), end == total)
            } else {
                (IconName::ChevronLeft, ui::t("Previous page"), offset == 0)
            };
            let pager = match group {
                Group::Conflicts => "endpoint-conflict-page",
                Group::Paths => "endpoint-path-page",
            };
            IconButton::new((pager, usize::from(next)), icon)
                .icon_size(IconSize::Small)
                .tab_index(0_isize)
                .aria_label(label)
                .tooltip(Tooltip::text(label))
                .disabled(disabled)
                .on_click(self.current_click(cx, move |this, _, _, cx| {
                    let offset = match group {
                        Group::Conflicts => &mut this.conflict_offset,
                        Group::Paths => &mut this.path_offset,
                    };
                    if next && *offset + PAGE < total {
                        *offset += PAGE;
                    } else if !next {
                        *offset = offset.saturating_sub(PAGE);
                    }
                    cx.notify();
                }))
        };
        v_flex()
            .w_full()
            .min_w_0()
            .mt_2()
            .when(matches!(group, Group::Conflicts), |column| {
                column
                    .rounded_md()
                    .px_2()
                    .py_1()
                    .bg(cx.theme().status().warning.opacity(0.08))
            })
            .child(
                h_flex()
                    .w_full()
                    .gap_2()
                    .min_h(rems(1.8))
                    .when(matches!(group, Group::Conflicts), |row| {
                        row.child(
                            Icon::new(IconName::Warning)
                                .size(IconSize::Small)
                                .color(Color::Warning),
                        )
                    })
                    .child(
                        Label::new(title)
                            .weight(FontWeight::MEDIUM)
                            .color(color)
                            .size(LabelSize::Small),
                    )
                    .child(sublabel(count))
                    .when(total > PAGE, |row| {
                        row.child(div().flex_1())
                            .child(page_button(false))
                            .child(page_button(true))
                    }),
            )
            .child(
                h_flex().flex_wrap().gap_1().min_w_0().w_full().children(
                    entries
                        .get(offset..end)
                        .unwrap_or_default()
                        .iter()
                        .filter_map(|&other| {
                            let target = index.endpoints.get(other)?;
                            let label = match group {
                                Group::Conflicts => {
                                    format!("{} · {}", handler(target), target.module)
                                }
                                Group::Paths => target.path.clone(),
                            };
                            let tooltip = route_label(target);
                            Some(
                                Button::new((id, other), label)
                                    .start_icon(
                                        Icon::new(IconName::ArrowRight).size(IconSize::XSmall),
                                    )
                                    .label_size(LabelSize::Small)
                                    .color(Color::Accent)
                                    .truncate(true)
                                    .tab_index(0_isize)
                                    .aria_label(tooltip.clone())
                                    .tooltip(Tooltip::text(tooltip))
                                    .on_click(
                                        self.current_click(cx, move |this, _, window, cx| {
                                            this.reveal(other, window, cx)
                                        }),
                                    ),
                            )
                        }),
                ),
            )
    }

    fn details(&self, index: &EndpointIndex, endpoint: &Endpoint, cx: &Context<Self>) -> Div {
        let mapping = origin_label(endpoint.origin);
        let header = v_flex()
            .gap_1()
            .w_full()
            .min_w_0()
            .child(
                h_flex()
                    .id("endpoint-title")
                    .min_w_0()
                    .gap_2()
                    .w_full()
                    .flex_wrap()
                    .tooltip(Tooltip::text(route_label(endpoint)))
                    .child(method_label(endpoint, false, cx))
                    .child(
                        Label::new(endpoint.path.clone())
                            .buffer_font(cx)
                            .size(LabelSize::Large)
                            .weight(FontWeight::SEMIBOLD)
                            .truncate(),
                    ),
            )
            .child(
                h_flex()
                    .gap_2()
                    .min_w_0()
                    .flex_wrap()
                    .child(
                        Icon::new(IconName::Box)
                            .size(IconSize::Small)
                            .color(Color::Muted),
                    )
                    .child(sublabel(endpoint.module.clone()))
                    .when(endpoint.test, |row| {
                        row.child(sublabel(ui::t("Test sources")))
                    })
                    .when(endpoint.uncertain, |row| {
                        row.child(
                            sublabel(ui::t("Incomplete mapping evidence")).color(Color::Warning),
                        )
                    }),
            );
        let mut detail = v_flex()
            .w_full()
            .min_w_0()
            .flex_none()
            .px_4()
            .py_3()
            .child(header);
        if !endpoint.conflicts.is_empty() {
            detail = detail.child(self.links(index, Group::Conflicts, &endpoint.conflicts, cx));
        }
        let mut sources = v_flex().mt_2().min_w_0().w_full();
        // A functional route or fallback server entry may only name a route
        // expression. Do not offer it as a resolved handler method.
        if endpoint.location != endpoint.mapping {
            sources = sources.child(self.source_row(
                "endpoint-handler",
                ui::t("Handler method"),
                &endpoint.method,
                &endpoint.location,
                cx,
            ));
        }
        if !endpoint.controller.is_empty() {
            let label = if matches!(endpoint.origin, Origin::Functional | Origin::Indexed) {
                ui::t("Source")
            } else {
                ui::t("Controller")
            };
            sources = sources.child(self.source_row(
                "endpoint-controller",
                label,
                &endpoint.controller,
                &endpoint.controller_location,
                cx,
            ));
        }
        if let Some(location) = &endpoint.type_mapping {
            sources = sources.child(self.source_row(
                "endpoint-prefix",
                ui::t("Class mapping"),
                ui::t("Base path"),
                location,
                cx,
            ));
        }
        sources = sources.child(self.source_row(
            "endpoint-mapping",
            ui::t("Mapping declaration"),
            mapping,
            &endpoint.mapping,
            cx,
        ));
        detail = detail.child(sources);
        let conditions = [
            (ui::t("Query parameters"), &endpoint.params),
            (ui::t("Headers"), &endpoint.headers),
            (ui::t("Consumes"), &endpoint.consumes),
            (ui::t("Produces"), &endpoint.produces),
        ];
        if conditions.iter().any(|(_, values)| !values.is_empty()) || endpoint.version.is_some() {
            detail = detail.child(
                section(ui::t("Mapping conditions"), cx)
                    .children(
                        conditions
                            .into_iter()
                            .filter(|(_, values)| !values.is_empty())
                            .map(|(label, values)| fact(label, values.join(" · "), cx)),
                    )
                    .when_some(endpoint.version.as_ref(), |column, version| {
                        column.child(fact(ui::t("Version"), version.clone(), cx))
                    }),
            );
        }
        if !endpoint.parameters.is_empty() {
            detail = detail.child(
                section(ui::t("Request parameters"), cx).children(
                    endpoint
                        .parameters
                        .iter()
                        .enumerate()
                        .map(|(position, parameter)| self.parameter_row(position, parameter, cx)),
                ),
            );
        }
        let body = if endpoint.response_body {
            ui::t("Response body")
        } else if matches!(endpoint.origin, Origin::Functional | Origin::Indexed)
            || endpoint.uncertain
        {
            ui::t("Unknown")
        } else {
            ui::t("No @ResponseBody")
        };
        detail = detail.child(
            section(ui::t("Handler response"), cx)
                .child(fact(
                    ui::t("Return type"),
                    endpoint
                        .response_type
                        .clone()
                        .unwrap_or_else(|| ui::t("Unknown").to_owned()),
                    cx,
                ))
                .child(fact(ui::t("Response handling"), body.to_owned(), cx)),
        );
        if !self.other_paths.is_empty() {
            detail = detail.child(self.links(index, Group::Paths, &self.other_paths, cx));
        }
        detail
    }
}

impl EndpointExplorer {
    fn key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let key = event.keystroke.key.as_str();
        let mapping = key == "enter" && event.keystroke.modifiers == Modifiers::shift();
        if event.keystroke.modifiers.modified() && !mapping {
            return;
        }
        let searching = self
            .search_field
            .focus_handle(cx)
            .contains_focused(window, cx);
        if key == "escape" {
            if !self.focus.is_focused(window) {
                self.focus.focus(window, cx);
            } else if self.search.active() {
                self.clear_search(window, cx);
                self.refilter(cx);
            } else {
                return;
            }
        } else if self.focus.is_focused(window) || searching {
            match key {
                "/" if !searching => self.search_field.focus_handle(cx).focus(window, cx),
                "up" | "down" | "home" | "end" if !self.matches.is_empty() => {
                    let last = self.matches.len() - 1;
                    let row = match key {
                        "up" => self.selected_row.unwrap_or_default().saturating_sub(1),
                        "down" => self.selected_row.map_or(0, |row| (row + 1).min(last)),
                        "home" if !searching => 0,
                        "end" if !searching => last,
                        _ => return,
                    };
                    if Some(row) != self.selected_row {
                        self.select_row(row, cx);
                    }
                }
                "enter" => {
                    if let Some(endpoint) = self.endpoint() {
                        let location = if mapping {
                            &endpoint.mapping
                        } else {
                            &endpoint.location
                        };
                        self.open(location.clone(), window, cx);
                    }
                }
                _ => return,
            }
        } else {
            return;
        }
        cx.stop_propagation();
        cx.notify();
    }

    fn message(&self) -> &'static str {
        if self.tree.is_none() {
            return ui::t("Choose a worktree to explore Spring endpoints");
        }
        match &self.state {
            State::Message(message) => message,
            State::Stale => ui::t("Spring results are out of date"),
            State::Configure => {
                ui::t("Select a trusted Spring Tools JAR in user settings to discover endpoints.")
            }
            State::Failed => ui::t("Spring Tools failed"),
            State::Indexed(..) => match &self.index {
                None if self.loading.is_some() => ui::t("Indexing Spring endpoints…"),
                None => ui::t("Could not index Spring endpoints"),
                Some(_) if self.searching.is_some() => ui::t("Searching…"),
                Some(index) if index.endpoints.is_empty() => {
                    ui::t("No static Spring endpoints found")
                }
                Some(_) if self.matches.is_empty() => ui::t("No matches"),
                Some(_) if self.search.scope.is_some() => {
                    ui::t("Select one of the handlers at the cursor")
                }
                Some(_) => ui::t("No Spring endpoint at the cursor"),
            },
        }
    }

    fn empty(&self, cx: &Context<Self>) -> Div {
        let failed = matches!(self.state, State::Failed);
        let retry_index = matches!(self.state, State::Indexed(..))
            && self.loading.is_none()
            && self.index.is_none();
        v_flex()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .p_3()
            .gap_2()
            .items_center()
            .justify_center()
            .child(
                Icon::new(IconName::Server)
                    .size(IconSize::Custom(rems(1.5)))
                    .color(Color::Muted),
            )
            .child(
                Label::new(self.message())
                    .color(Color::Muted)
                    .text_center()
                    .line_clamp(3),
            )
            .when(failed || matches!(self.state, State::Configure), |column| {
                column.child(
                    Button::new("endpoint-select-spring", ui::t("Select Spring Tools JAR"))
                        .style(ButtonStyle::Outlined)
                        .tab_index(0_isize)
                        .on_click(|_, window, cx| {
                            window.dispatch_action(Box::new(SelectSpringLanguageServer), cx)
                        }),
                )
            })
            .when(failed || retry_index, |column| {
                column.child(
                    Button::new("endpoint-retry-index", ui::t("Retry"))
                        .tab_index(0_isize)
                        .on_click(cx.listener(|this, _, _, cx| {
                            if let Some(tree) = this.tree
                                && matches!(this.state, State::Failed)
                            {
                                this.project.update(cx, |project, cx| {
                                    project.restart_spring_tools(tree, cx)
                                });
                            }
                            this.reload(cx);
                        })),
                )
            })
            .when(
                self.search.active()
                    && self.matches.is_empty()
                    && self.searching.is_none()
                    && self.index.is_some(),
                |column| {
                    column.child(
                        Button::new("endpoint-clear", ui::t("Clear filters"))
                            .tab_index(0_isize)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.clear_search(window, cx);
                                this.refilter(cx);
                            })),
                    )
                },
            )
    }
}

impl Render for EndpointExplorer {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let compact = self.compact;
        let owner = cx.entity();
        let detail = if let (Some(index), Some(endpoint)) = (&self.index, self.endpoint()) {
            v_flex()
                .id("endpoint-detail")
                .min_w_0()
                .min_h_0()
                .flex_1()
                .overflow_y_scroll()
                .track_scroll(&self.detail_scroll)
                .child(self.details(index, endpoint, cx))
                .vertical_scrollbar_for(&self.detail_scroll, window, cx)
                .into_any_element()
        } else {
            self.empty(cx).into_any_element()
        };
        v_flex()
            .size_full()
            .min_w_0()
            .overflow_hidden()
            .bg(cx.theme().colors().editor_background)
            .track_focus(&self.focus)
            .tab_group()
            .key_context("SpringEndpointExplorer")
            .capture_key_down(cx.listener(Self::key_down))
            .child(
                canvas(
                    move |bounds, window, cx| {
                        let narrow = bounds.size.width < rems(57.).to_pixels(window.rem_size());
                        if narrow != compact {
                            owner.update(cx, |this, cx| {
                                this.compact = narrow;
                                cx.notify();
                            });
                        }
                    },
                    |_, _, _, _| (),
                )
                .absolute()
                .size_full(),
            )
            .child(self.toolbar(cx))
            .child(
                div()
                    .flex()
                    .flex_1()
                    .w_full()
                    .min_h_0()
                    .min_w_0()
                    .when(self.compact, |body| body.flex_col())
                    .child(self.sidebar(window, cx))
                    .child(detail),
            )
    }
}

impl Focusable for EndpointExplorer {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl EventEmitter<()> for EndpointExplorer {}

impl Item for EndpointExplorer {
    type Event = ();

    fn deactivated(&mut self, _: &mut Window, _: &mut Context<Self>) {
        self.navigation = None;
    }

    fn tab_content_text(&self, _: usize, _: &App) -> SharedString {
        ui::t("REST Endpoint Explorer").into()
    }

    fn tab_icon(&self, _: &Window, _: &App) -> Option<Icon> {
        Some(Icon::new(IconName::Server))
    }

    fn show_toolbar(&self) -> bool {
        false
    }
}

#[cfg(any(test, feature = "test-support"))]
pub enum Drive {
    Select(usize),
    Search(String),
    Method(Option<String>),
    Filter(Filter),
    Definition,
    Mapping,
    Controller,
    Parameter(usize),
    Follow(usize),
    Synthetic(Arc<EndpointIndex>),
    Refresh,
}

#[cfg(any(test, feature = "test-support"))]
pub struct Snapshot {
    pub index: Arc<EndpointIndex>,
    pub selected: Option<usize>,
    pub matches: usize,
    pub visible: Vec<usize>,
}

#[cfg(any(test, feature = "test-support"))]
fn item(workspace: &Workspace, cx: &App) -> anyhow::Result<Entity<EndpointExplorer>> {
    use anyhow::Context as _;
    workspace
        .item_of_type::<EndpointExplorer>(cx)
        .context("REST Endpoint Explorer is not open")
}

#[cfg(any(test, feature = "test-support"))]
pub fn ready(workspace: &Workspace, cx: &App) -> anyhow::Result<Option<Snapshot>> {
    let item = item(workspace, cx)?;
    let this = item.read(cx);
    anyhow::ensure!(!this.open_failed, "Could not open Spring source");
    if this.loading.is_some()
        || this.searching.is_some()
        || this.navigation.is_some()
        || !this.is_current(cx)
    {
        return Ok(None);
    }
    let Some(index) = this.index.clone() else {
        anyhow::ensure!(
            !matches!(
                this.state,
                State::Failed | State::Configure | State::Indexed(..)
            ),
            "{}",
            this.message()
        );
        return Ok(None);
    };
    Ok(Some(Snapshot {
        index,
        selected: this.selected(),
        matches: this.matches.len(),
        visible: this.matches.clone(),
    }))
}

#[cfg(any(test, feature = "test-support"))]
pub fn drive(
    workspace: &Workspace,
    command: Drive,
    window: &mut Window,
    cx: &mut App,
) -> anyhow::Result<()> {
    use anyhow::{Context as _, ensure};
    item(workspace, cx)?.update(cx, |this, cx| {
        this.focus.focus(window, cx);
        match command {
            Drive::Synthetic(index) => {
                this.invalidate(cx);
                this.source = None;
                this.clear_search(window, cx);
                this.synthetic = true;
                this.state = State::Indexed(index.index.clone(), false);
                this.index = Some(index);
                this.search(None, cx);
            }
            Drive::Refresh => {
                this.remember_selection();
                this.reload(cx);
            }
            Drive::Search(query) => {
                this.search_field
                    .read(cx)
                    .editor()
                    .clone()
                    .set_text(&query, window, cx);
                this.search.query = query;
                this.refilter(cx);
            }
            Drive::Method(method) => {
                this.search.method = method;
                this.refilter(cx);
            }
            Drive::Filter(filter) => {
                this.search.filter = filter;
                this.refilter(cx);
            }
            Drive::Select(id) => {
                ensure!(this.is_current(cx), "Endpoint index has changed");
                let row = this
                    .matches
                    .iter()
                    .position(|candidate| *candidate == id)
                    .context("Endpoint is not in the filtered list")?;
                this.select_row(row, cx);
            }
            command => {
                ensure!(this.is_current(cx), "Endpoint index has changed");
                let endpoint = this.endpoint().context("No selected endpoint")?;
                let location = match command {
                    Drive::Follow(id) => {
                        ensure!(
                            this.other_paths.contains(&id) || endpoint.conflicts.contains(&id),
                            "No related endpoint"
                        );
                        this.reveal(id, window, cx);
                        return Ok(());
                    }
                    Drive::Definition => &endpoint.location,
                    Drive::Mapping => &endpoint.mapping,
                    Drive::Controller => &endpoint.controller_location,
                    Drive::Parameter(position) => endpoint
                        .parameters
                        .get(position)
                        .and_then(|parameter| parameter.location.as_ref())
                        .context("Missing parameter location")?,
                    _ => anyhow::bail!("Unknown endpoint command"),
                };
                ensure!(!this.synthetic, "Cannot open synthetic sources");
                this.open(location.clone(), window, cx);
            }
        }
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use editor::test::editor_lsp_test_context::EditorLspTestContext;
    use gpui::TestAppContext;
    use language::{Language, LanguageConfig, LanguageMatcher};

    async fn explorer(cx: &mut TestAppContext) -> EditorLspTestContext {
        cx.update(init);
        let language = Language::new(
            LanguageConfig {
                name: "Java".into(),
                matcher: Arc::new(LanguageMatcher {
                    path_suffixes: vec!["java".into()],
                    ..Default::default()
                }),
                ..Default::default()
            },
            None,
        );
        let mut cx = EditorLspTestContext::new(language, Default::default(), cx).await;
        cx.set_state("/*😀*/ class «ItemControllerˇ» {}");
        cx.run_until_parked();
        cx.dispatch_action(ShowSpringEndpoints);
        cx.run_until_parked();
        cx
    }

    fn snapshot(cx: &mut EditorLspTestContext) -> Snapshot {
        cx.update_workspace(|workspace, _, cx| ready(workspace, cx))
            .expect("no endpoint error")
            .expect("ready endpoints")
    }

    fn run(cx: &mut EditorLspTestContext, command: Drive) -> Snapshot {
        cx.update_workspace(|workspace, window, cx| drive(workspace, command, window, cx))
            .expect("endpoint action");
        cx.run_until_parked();
        snapshot(cx)
    }

    fn from_source(cx: &mut EditorLspTestContext, location: Location) -> Snapshot {
        cx.update_workspace(|workspace, _, cx| {
            item(workspace, cx)
                .expect("explorer")
                .update(cx, |this, cx| {
                    this.source = Some(Source {
                        location,
                        path: None,
                    });
                    this.search(None, cx);
                });
        });
        cx.run_until_parked();
        snapshot(cx)
    }

    #[gpui::test]
    async fn endpoints_use_selection_start_and_reactivate_the_java_editor(cx: &mut TestAppContext) {
        let mut cx = explorer(cx).await;
        let view = cx.update_workspace(|workspace, _, cx| {
            let item = item(workspace, cx).expect("open explorer");
            let explorer = item.read(cx);
            assert!(matches!(explorer.state, State::Message(_)));
            assert_eq!(
                explorer
                    .source
                    .as_ref()
                    .map(|source| source.location.range.start),
                Some(lsp::Position::new(
                    0,
                    "/*😀*/ class ".encode_utf16().count() as u32
                ))
            );
            item
        });
        cx.dispatch_action(ShowSpringEndpoints);
        cx.run_until_parked();
        cx.update_workspace(|workspace, window, cx| {
            assert_eq!(workspace.items_of_type::<EndpointExplorer>(cx).count(), 1);
            assert_eq!(
                workspace.active_item_as::<EndpointExplorer>(cx),
                Some(view.clone())
            );
            view.update(cx, |this, cx| {
                this.navigate(Task::ready(Err(anyhow::anyhow!("vanished"))), window, cx);
            });
        });
        cx.run_until_parked();
        let location = cx.multibuffer(|buffer, cx| {
            let buffer = buffer.as_singleton().expect("Java editor");
            let document = buffer.read(cx);
            project::Location {
                range: document.anchor_before(0)..document.anchor_after(2),
                buffer,
            }
        });
        cx.update_workspace(|_, window, cx| {
            view.update(cx, |this, cx| {
                assert!(this.open_failed);
                this.navigate(Task::ready(Ok(location)), window, cx);
            });
        });
        cx.run_until_parked();
        cx.update_workspace(|workspace, _, cx| {
            let (_, source) = editor_source(workspace, cx).expect("active editor");
            assert_eq!(source.range.start, lsp::Position::new(0, 0));
            assert!(!view.read(cx).open_failed);
        });
    }

    #[gpui::test]
    async fn endpoint_search_uses_the_input_keyboard_and_filters(cx: &mut TestAppContext) {
        let mut cx = explorer(cx).await;
        let initial = run(&mut cx, Drive::Synthetic(EndpointIndex::synthetic(10_000)));
        assert_eq!(initial.matches, 10_000);
        assert_eq!(initial.selected, Some(0));
        cx.simulate_keystrokes("end");
        assert_eq!(snapshot(&mut cx).selected, Some(9999));
        cx.simulate_keystrokes("home down");
        assert_eq!(snapshot(&mut cx).selected, Some(1));
        cx.simulate_keystrokes("/");
        cx.simulate_input("ItemController GET /api/items/9876");
        cx.run_until_parked();
        let filtered = snapshot(&mut cx);
        assert_eq!(filtered.matches, 1);
        let selected = filtered.selected.expect("GET result");
        assert_eq!(
            filtered.index.endpoints.get(selected).expect("route").path,
            "/api/items/9876"
        );
        cx.simulate_keystrokes("escape escape");
        cx.run_until_parked();
        assert_eq!(snapshot(&mut cx).matches, 10_000);
        let post = run(&mut cx, Drive::Method(Some("POST".into())));
        assert_eq!(post.matches, 5000);
        assert!(post.visible.iter().all(|id| {
            post.index
                .endpoints
                .get(*id)
                .is_some_and(|route| route.methods == ["POST"])
        }));
        let none = run(&mut cx, Drive::Filter(Filter::Conflicts));
        assert_eq!(none.matches, 0);
        assert_eq!(none.selected, None);
    }

    #[gpui::test]
    async fn endpoint_selection_is_scoped_for_multiple_handlers_and_empty_for_a_miss(
        cx: &mut TestAppContext,
    ) {
        let mut cx = explorer(cx).await;
        let mut index = EndpointIndex::synthetic(5);
        let rows = &mut Arc::get_mut(&mut index).expect("fresh index").endpoints;
        let mut controller = rows.first().expect("first").controller_location.clone();
        controller.range = lsp::Range::new(lsp::Position::new(100, 0), lsp::Position::new(100, 9));
        for endpoint in rows.iter_mut().skip(2) {
            endpoint.controller_location = controller.clone();
        }
        Arc::get_mut(&mut index)
            .expect("fresh index")
            .reindex_test_locations();
        run(&mut cx, Drive::Synthetic(index));
        let multiple = from_source(&mut cx, controller.clone());
        assert_eq!(multiple.visible, [2, 3, 4]);
        assert_eq!(multiple.selected, None);
        cx.simulate_keystrokes("down");
        assert_eq!(snapshot(&mut cx).selected, Some(2));
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        assert_eq!(snapshot(&mut cx).matches, 5);
        controller.range.start = controller.range.end;
        let missed = from_source(&mut cx, controller);
        assert_eq!(missed.selected, None);
        assert_eq!(missed.matches, 5);
        cx.simulate_keystrokes("down");
        assert_eq!(snapshot(&mut cx).selected, Some(0));
    }

    #[gpui::test]
    async fn endpoint_paths_preserve_selection_and_reveal_conflicting_handlers(
        cx: &mut TestAppContext,
    ) {
        let mut cx = explorer(cx).await;
        let mut index = EndpointIndex::synthetic(4);
        let rows = &mut Arc::get_mut(&mut index).expect("fresh index").endpoints;
        let first = rows.first().expect("first").clone();
        let second = rows.get_mut(1).expect("second");
        second.location = first.location.clone();
        second.method = first.method.clone();
        second.methods = first.methods.clone();
        second.conflicts.push(2);
        second.origin = Origin::Inherited;
        second.params.push("view=full".into());
        second.headers.push("X-Tenant".into());
        second.produces.push("application/json".into());
        second.parameters.push(Parameter {
            kind: "PathVariable".into(),
            name: "id".into(),
            ty: Some("String".into()),
            required: true,
            location: Some(second.mapping.clone()),
        });
        rows.get_mut(2).expect("third").conflicts.push(1);
        Arc::get_mut(&mut index)
            .expect("fresh index")
            .reindex_test_locations();
        run(&mut cx, Drive::Synthetic(index.clone()));
        let alternatives = from_source(&mut cx, first.location);
        assert_eq!(alternatives.selected, Some(0));
        assert_eq!(alternatives.matches, 4);
        let first_only = run(&mut cx, Drive::Search("/api/items/0".into()));
        assert_eq!(first_only.matches, 1);
        let second = run(&mut cx, Drive::Follow(1));
        assert_eq!(second.matches, 4);
        assert_eq!(second.selected, Some(1));
        cx.update_workspace(|workspace, _, cx| {
            item(workspace, cx)
                .expect("explorer")
                .update(cx, |this, cx| {
                    this.remember_selection();
                    this.search(None, cx);
                });
        });
        cx.run_until_parked();
        assert_eq!(snapshot(&mut cx).selected, Some(1));
        let conflicts = run(&mut cx, Drive::Filter(Filter::Conflicts));
        assert_eq!(conflicts.visible, [1, 2]);
        let third = run(&mut cx, Drive::Follow(2));
        assert_eq!(third.selected, Some(2));
        cx.update_workspace(|workspace, window, cx| {
            assert!(drive(workspace, Drive::Follow(3), window, cx).is_err());
            assert!(drive(workspace, Drive::Definition, window, cx).is_err());
        });
    }

    #[gpui::test]
    async fn endpoint_search_discards_superseded_results_and_revoked_locations(
        cx: &mut TestAppContext,
    ) {
        let mut cx = explorer(cx).await;
        let mut fresh = EndpointIndex::synthetic(15);
        Arc::get_mut(&mut fresh).expect("fresh index").limited = true;
        cx.update_workspace(|workspace, window, cx| {
            for command in [
                Drive::Synthetic(EndpointIndex::synthetic(1_000)),
                Drive::Search("/api/items/999".into()),
                Drive::Synthetic(fresh.clone()),
                Drive::Search("item14".into()),
            ] {
                drive(workspace, command, window, cx).expect("update query");
            }
        });
        cx.run_until_parked();
        let filtered = snapshot(&mut cx);
        assert!(Arc::ptr_eq(&filtered.index, &fresh));
        assert_eq!(filtered.matches, 1);
        assert_eq!(
            filtered
                .index
                .endpoints
                .get(filtered.selected.expect("selection"))
                .expect("route")
                .method,
            "item14"
        );
        cx.update_workspace(|workspace, window, cx| {
            drive(workspace, Drive::Search("item".into()), window, cx).expect("search");
            item(workspace, cx)
                .expect("explorer")
                .update(cx, |this, cx| this.invalidate(cx));
        });
        cx.run_until_parked();
        cx.update_workspace(|workspace, window, cx| {
            let view = item(workspace, cx).expect("explorer");
            let this = view.read(cx);
            assert!(this.index.is_none() && this.searching.is_none() && this.navigation.is_none());
            assert!(
                this.matches.is_empty() && this.selected().is_none() && this.other_paths.is_empty()
            );
            assert!(drive(workspace, Drive::Mapping, window, cx).is_err());
        });
    }
}
