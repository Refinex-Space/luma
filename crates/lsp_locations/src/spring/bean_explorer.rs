use super::{State, editor_source};
use editor::actions::{SelectSpringLanguageServer, ShowSpringBeanGraph};
use gpui::{
    ClickEvent, Entity, EventEmitter, FocusHandle, Focusable, FontWeight, KeyDownEvent,
    PathBuilder, ScrollHandle, ScrollStrategy, Task, UniformListScrollHandle, WeakEntity, canvas,
    point, uniform_list,
};
use project::{
    Event, Project, WorktreeId,
    spring::{
        beans::{Bean, Location},
        graph::{
            Availability, BeanGraph, Confidence, Edge, Filter, InjectionKind, Origin, Reason,
            Scenario,
        },
    },
    trusted_worktrees::{TrustedWorktrees, TrustedWorktreesEvent},
};
use std::{ops::Range, sync::Arc};
use ui::{
    ButtonLike, ContextMenu, ListItem, PopoverMenu, ScrollAxes, Scrollbars, Tooltip, WithScrollbar,
    prelude::*,
};
use ui_input::{ErasedEditorEvent, InputField};
use util::ResultExt as _;
use workspace::{Item, Workspace};

pub(super) fn init(cx: &mut App) {
    cx.observe_new(|workspace: &mut Workspace, _, _| {
        workspace.register_action(|workspace, _: &ShowSpringBeanGraph, window, cx| {
            let project = workspace.project().clone();
            let item = workspace.item_of_type::<BeanExplorer>(cx);
            let (tree, source) = if let Some(active) = workspace.active_item_as::<BeanExplorer>(cx)
            {
                (active.read(cx).tree, None)
            } else if let Some(source) = editor_source(workspace, cx) {
                (Some(source.0), Some(source.1))
            } else {
                let mut trees = project.read(cx).visible_worktrees(cx);
                let first = trees.next().map(|tree| tree.read(cx).id());
                (first.filter(|_| trees.next().is_none()), None)
            };
            if let Some(item) = item {
                item.update(cx, |this, cx| this.show(tree, source, window, cx));
                workspace.activate_item(&item, true, true, window, cx);
            } else {
                let workspace_handle = cx.weak_entity();
                let item = cx.new(|cx| {
                    let mut item = BeanExplorer::new(workspace_handle, project, window, cx);
                    item.show(tree, source, window, cx);
                    item
                });
                workspace.add_item_to_active_pane(Box::new(item), None, true, window, cx);
            }
        });
    })
    .detach();
}

const PREVIEW: usize = 3;
const PAGE_SIZE: usize = 6;

#[derive(Clone, Copy, Default)]
struct Page {
    start: usize,
    expanded: bool,
}

impl Page {
    fn range(self, total: usize) -> Range<usize> {
        let count = if self.expanded { PAGE_SIZE } else { PREVIEW };
        self.start.min(total)..self.start.saturating_add(count).min(total)
    }

    fn next(&mut self, total: usize) {
        if self.range(total).end < total {
            if self.expanded {
                self.start += PAGE_SIZE;
            }
            self.expanded = true;
        }
    }

    fn previous(&mut self) {
        if self.start == 0 {
            self.expanded = false;
        } else {
            self.start = self.start.saturating_sub(PAGE_SIZE);
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Group {
    Consumers,
    Dependencies,
    Conditions,
    Cycle,
}

#[derive(Default)]
struct Pages {
    consumers: Page,
    dependencies: Page,
    conditions: Page,
    cycle: Page,
}

impl Pages {
    fn page(&mut self, group: Group) -> &mut Page {
        match group {
            Group::Consumers => &mut self.consumers,
            Group::Dependencies => &mut self.dependencies,
            Group::Conditions => &mut self.conditions,
            Group::Cycle => &mut self.cycle,
        }
    }

    fn visible<'a>(&self, graph: &'a BeanGraph, node: usize, outgoing: bool) -> &'a [usize] {
        let (edges, page) = if outgoing {
            (graph.outgoing(node), self.dependencies)
        } else {
            (graph.incoming(node), self.consumers)
        };
        edges.get(page.range(edges.len())).unwrap_or_default()
    }
}

struct BeanExplorer {
    workspace: WeakEntity<Workspace>,
    project: Entity<Project>,
    tree: Option<WorktreeId>,
    source: Option<Location>,
    state: State,
    graph: Option<Arc<BeanGraph>>,
    loading: Option<Task<()>>,
    searching: Option<Task<()>>,
    sites: Option<Task<()>>,
    navigation: Option<Task<()>>,
    generation: u64,
    open_failed: bool,
    sites_failed: bool,
    focus: FocusHandle,
    search_field: Entity<InputField>,
    query: String,
    filter: Filter,
    profiles: Entity<InputField>,
    properties: Entity<InputField>,
    show_scenario: bool,
    invalid_scenario: bool,
    scenario: Scenario,
    matches: Vec<usize>,
    selected_row: Option<usize>,
    pages: Pages,
    list_scroll: UniformListScrollHandle,
    detail_scroll: ScrollHandle,
    compact: bool,
    #[cfg(any(test, feature = "test-support"))]
    synthetic: bool,
}

impl BeanExplorer {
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
                TrustedWorktreesEvent::Restricted(changed, _) if *changed == store => {
                    this.remember_selection();
                    this.invalidate(cx)
                }
                TrustedWorktreesEvent::Trusted(changed, _) if *changed == store => this.sync(cx),
                _ => {}
            })
            .detach();
        }
        let search_field = cx.new(|cx| {
            InputField::new(window, cx, ui::t("Search Spring beans…"))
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
                                if query != this.query {
                                    this.query = query;
                                    this.search(None, cx);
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
            graph: None,
            loading: None,
            searching: None,
            sites: None,
            navigation: None,
            generation: 0,
            open_failed: false,
            sites_failed: false,
            focus: cx.focus_handle(),
            search_field,
            query: String::new(),
            filter: Filter::All,
            profiles: cx.new(|cx| {
                InputField::new(window, cx, ui::t("dev, local"))
                    .label(ui::t("Active profiles"))
                    .tab_index(0)
            }),
            properties: cx.new(|cx| {
                InputField::new(window, cx, ui::t("feature.enabled=true, !legacy.mode"))
                    .label(ui::t("Non-sensitive properties"))
                    .tab_index(0)
            }),
            show_scenario: false,
            invalid_scenario: false,
            scenario: Scenario::default(),
            matches: Vec::new(),
            selected_row: None,
            pages: Pages::default(),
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
        if tree != self.tree {
            self.clear_scenario(window, cx);
        }
        if source.is_some() || tree != self.tree {
            self.reset_query(window, cx);
        }
        if tree == self.tree && source.is_none() {
            self.remember_selection();
        } else {
            self.source = source;
        }
        self.tree = tree;
        self.reload(cx);
    }

    fn reset_query(&mut self, window: &mut Window, cx: &mut App) {
        self.query.clear();
        self.filter = Filter::All;
        self.search_field
            .read(cx)
            .editor()
            .clone()
            .clear(window, cx);
    }

    fn clear_scenario(&mut self, window: &mut Window, cx: &mut App) {
        self.profiles.read(cx).editor().clone().clear(window, cx);
        self.properties.read(cx).editor().clone().clear(window, cx);
        self.scenario = Scenario::default();
        self.show_scenario = false;
        self.invalid_scenario = false;
    }

    fn invalidate(&mut self, cx: &mut Context<Self>) {
        self.generation += 1;
        self.loading = None;
        self.searching = None;
        self.sites = None;
        self.navigation = None;
        self.graph = None;
        // Only retain a location for re-resolution on the same worktree, never a node ID.
        if self.tree.is_none() {
            self.source = None;
        }
        self.state = State::Stale;
        self.matches.clear();
        self.selected_row = None;
        self.pages = Pages::default();
        self.sites_failed = false;
        self.open_failed = false;
        #[cfg(any(test, feature = "test-support"))]
        {
            self.synthetic = false;
        }
        cx.notify();
    }

    fn sync(&mut self, cx: &mut Context<Self>) {
        if self.tree.is_none() || self.is_current(cx) {
            return;
        }
        self.remember_selection();
        self.reload(cx);
    }

    fn is_current(&self, cx: &App) -> bool {
        #[cfg(any(test, feature = "test-support"))]
        if self.synthetic {
            return true;
        }
        self.state
            .matches(&State::read(self.project.read(cx), self.tree, cx))
    }

    fn selected(&self) -> Option<usize> {
        self.matches.get(self.selected_row?).copied()
    }

    fn remember_selection(&mut self) {
        if let (Some(graph), Some(id)) = (&self.graph, self.selected()) {
            self.source = graph.index.beans.get(id).map(|bean| bean.location.clone());
        }
    }

    fn reload(&mut self, cx: &mut Context<Self>) {
        self.invalidate(cx);
        self.state = State::read(self.project.read(cx), self.tree, cx);
        let (Some(tree), State::Indexed(index, _)) = (self.tree, &self.state) else {
            return;
        };
        let index = index.clone();
        let generation = self.generation;
        let task = self.project.update(cx, |project, cx| {
            project.spring_bean_graph_at(tree, self.scenario.clone(), self.source.clone(), cx)
        });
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
                    Ok(graph) if Arc::ptr_eq(&graph.index, &index) => {
                        this.graph = Some(graph);
                        this.search(None, cx);
                    }
                    _ => cx.notify(),
                }
            })
            .log_err();
        }));
    }

    fn apply(&mut self, cx: &mut Context<Self>) {
        let profiles = self.profiles.read(cx).text(cx);
        let properties = self.properties.read(cx).text(cx);
        let Ok(scenario) = Scenario::parse(&profiles, &properties) else {
            self.invalid_scenario = true;
            cx.notify();
            return;
        };
        self.invalid_scenario = false;
        if scenario != self.scenario {
            self.scenario = scenario;
            self.remember_selection();
            self.reload(cx);
        }
        cx.notify();
    }

    fn search(&mut self, preferred: Option<usize>, cx: &mut Context<Self>) {
        let Some(graph) = self.graph.clone() else {
            cx.notify();
            return;
        };
        let preferred = preferred.or_else(|| self.selected());
        let source = self.source.clone();
        let filter = self.filter;
        let query = self.query.clone();
        self.generation += 1;
        let generation = self.generation;
        self.matches.clear();
        self.selected_row = None;
        self.navigation = None;
        self.sites = None;
        self.open_failed = false;
        self.sites_failed = false;
        let task = cx.background_spawn({
            let graph = graph.clone();
            async move {
                let matches = graph.search(query.trim(), filter);
                let first = (!matches.is_empty()).then_some(0);
                let find = |id| {
                    matches
                        .iter()
                        .position(|candidate| *candidate == id)
                        .or(first)
                };
                let row = if let Some(source) = source {
                    graph.at(&source.path, source.range.start).and_then(find)
                } else {
                    preferred.and_then(find).or(first)
                };
                (matches, row)
            }
        });
        self.searching = Some(cx.spawn(async move |this, cx| {
            let (matches, row) = task.await;
            this.update(cx, |this, cx| {
                if this.generation != generation
                    || !this
                        .graph
                        .as_ref()
                        .is_some_and(|current| Arc::ptr_eq(current, &graph))
                {
                    return;
                }
                this.searching = None;
                if !this.is_current(cx) {
                    this.sync(cx);
                    return;
                }
                this.source = None;
                this.matches = matches;
                if let Some(row) = row {
                    this.select_row(row, cx);
                } else {
                    cx.notify();
                }
            })
            .log_err();
        }));
        cx.notify();
    }

    fn select_row(&mut self, row: usize, cx: &mut Context<Self>) {
        if row >= self.matches.len() {
            return;
        }
        self.selected_row = Some(row);
        self.pages = Pages::default();
        self.detail_scroll.set_offset(Default::default());
        self.list_scroll
            .scroll_to_item(row, ScrollStrategy::Nearest);
        self.load_sites(cx);
    }

    fn reveal(&mut self, node: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.focus.focus(window, cx);
        if let Some(row) = self.matches.iter().position(|candidate| *candidate == node) {
            self.select_row(row, cx);
        } else {
            self.reset_query(window, cx);
            self.search(Some(node), cx);
        }
    }

    fn load_sites(&mut self, cx: &mut Context<Self>) {
        self.generation += 1;
        self.sites = None;
        self.navigation = None;
        self.open_failed = false;
        self.sites_failed = false;
        cx.notify();
        #[cfg(any(test, feature = "test-support"))]
        if self.synthetic {
            return;
        }
        let (Some(tree), Some(graph), Some(node)) = (self.tree, &self.graph, self.selected())
        else {
            return;
        };
        let mut visible = self.pages.visible(graph, node, false).to_vec();
        visible.extend_from_slice(self.pages.visible(graph, node, true));
        visible.sort_unstable();
        visible.dedup();
        if visible.is_empty() {
            return;
        }
        let generation = self.generation;
        let task = self.project.update(cx, |project, cx| {
            project.load_spring_sites(tree, graph.clone(), visible, cx)
        });
        self.sites = Some(cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                if this.generation == generation {
                    this.sites = None;
                    this.sites_failed = result.is_err();
                    this.sync(cx);
                    cx.notify();
                }
            })
            .log_err();
        }));
    }

    fn turn_page(&mut self, group: Group, total: usize, next: bool, cx: &mut Context<Self>) {
        let page = self.pages.page(group);
        if next {
            page.next(total);
        } else {
            page.previous();
        }
        if matches!(group, Group::Dependencies | Group::Consumers) {
            self.load_sites(cx);
        } else {
            cx.notify();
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
        let (Some(tree), Some(graph)) = (self.tree, &self.graph) else {
            return;
        };
        let task = self.project.update(cx, |project, cx| {
            project.open_spring_location(tree, graph.index.revision, &graph.index, location, cx)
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
                // Activating the editor calls Item::deactivated on this explorer synchronously.
                // Release the entity before the workspace switches tabs.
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
                let Some((workspace, location)) = target else {
                    return;
                };
                super::navigate(workspace, location, false, window, cx);
            })
            .log_err();
        }));
        cx.notify();
    }
}

fn filter_label(filter: Filter) -> &'static str {
    match filter {
        Filter::All => ui::t("All beans"),
        Filter::Cycles => ui::t("Cycles"),
        Filter::Uncertain => ui::t("Uncertain"),
        Filter::Factories => ui::t("Factories"),
        Filter::Conditional => ui::t("Conditional"),
    }
}

fn origin_label(origin: Origin) -> &'static str {
    match origin {
        Origin::Component => ui::t("Component"),
        Origin::Configuration => ui::t("Configuration class"),
        Origin::FactoryMethod => ui::t("Factory method"),
        Origin::FactoryBean => ui::t("FactoryBean"),
        Origin::AutoConfiguration => ui::t("Auto-configuration"),
        Origin::Unknown => ui::t("Unknown origin"),
    }
}

fn availability(state: Availability) -> (&'static str, Color) {
    match state {
        Availability::Included => (ui::t("Included"), Color::Success),
        Availability::Excluded => (ui::t("Excluded"), Color::Muted),
        Availability::Unknown => (ui::t("Unknown"), Color::Warning),
    }
}

fn confidence(value: Confidence) -> (&'static str, Color) {
    match value {
        Confidence::Strong => (ui::t("Strong match"), Color::Accent),
        Confidence::Possible => (ui::t("Possible"), Color::Warning),
        Confidence::Unknown => (ui::t("Unknown"), Color::Warning),
        Confidence::Excluded => (ui::t("Excluded"), Color::Muted),
    }
}

fn reason(value: Reason) -> &'static str {
    match value {
        Reason::Unique => ui::t("Only matching type"),
        Reason::Qualifier => ui::t("Qualifier match"),
        Reason::Primary => ui::t("Primary candidate"),
        Reason::Name => ui::t("Name match"),
        Reason::Multiple => ui::t("Multiple candidates"),
        Reason::Alternative => ui::t("Alternative candidate"),
        Reason::Conditional => ui::t("Conditions unresolved"),
        Reason::FactoryProduct => ui::t("Unknown factory product"),
        Reason::Missing => ui::t("No visible candidate"),
        Reason::Collection => ui::t("Collection member"),
        Reason::Deferred => ui::t("Deferred injection"),
        Reason::Unsupported => ui::t("Unsupported injection"),
        Reason::Inactive => ui::t("Condition not met"),
        Reason::SelfReference => ui::t("Self-reference"),
        Reason::Limit => ui::t("Candidate limit reached"),
    }
}

fn site_label(site: InjectionKind) -> &'static str {
    match site {
        InjectionKind::Constructor => ui::t("Constructor"),
        InjectionKind::Field => ui::t("Field"),
        InjectionKind::Method => ui::t("Method"),
        InjectionKind::FactoryMethod => ui::t("Factory method"),
        InjectionKind::Unknown => ui::t("Unknown injection site"),
    }
}

fn file_line(location: &Location) -> String {
    let file = location
        .path
        .file_name()
        .unwrap_or_default()
        .to_string_lossy();
    format!("{file}:{}", location.range.start.line.saturating_add(1))
}

fn bean_label(bean: &Bean) -> String {
    format!(
        "{} · {}\n{} · {}",
        bean.name,
        bean.ty,
        bean.module,
        file_line(&bean.location)
    )
}

fn sublabel(text: impl Into<SharedString>) -> Label {
    Label::new(text)
        .size(LabelSize::Small)
        .color(Color::Muted)
        .truncate()
}

fn icon_button(id: impl Into<ElementId>, icon: IconName, label: &'static str) -> IconButton {
    IconButton::new(id, icon)
        .aria_label(label)
        .tooltip(Tooltip::text(label))
        .tab_index(0_isize)
}

fn neighbor(edge: &Edge, outgoing: bool) -> Option<usize> {
    if outgoing { edge.to } else { Some(edge.from) }
}

const CARD_HEIGHT: f32 = 3.5;
const ROW_HEIGHT: f32 = 4.25;
const LINK_WIDTH: f32 = 3.25;

fn connections(graph: &BeanGraph, edges: &[usize], outgoing: bool) -> impl IntoElement {
    let styles = edges
        .iter()
        .filter_map(|id| {
            let edge = graph.edges.get(*id)?;
            let color = if edge.cycle {
                Color::Warning
            } else {
                confidence(edge.confidence).1
            };
            Some((color, edge.confidence != Confidence::Strong))
        })
        .collect::<Vec<_>>();
    canvas(
        |_, _, _| (),
        move |bounds, _, window, cx| {
            let width = bounds.size.width;
            let middle = bounds.size.height * 0.5;
            let step = rems(ROW_HEIGHT).to_pixels(window.rem_size());
            let count = styles.len() as f32;
            for (index, (color, dashed)) in styles.iter().enumerate() {
                let offset = index as f32 - (count - 1.) * 0.5;
                let side = middle + step * offset;
                // Give each edge its own port on the central node so adjacent arrows stay distinct.
                let port = middle
                    + rems(CARD_HEIGHT).to_pixels(window.rem_size()) * (offset / (count + 1.));
                let (start, end) = if outgoing { (port, side) } else { (side, port) };
                let position = |x, y| bounds.origin + point(x, y);
                let mut line = PathBuilder::stroke(px(1.5));
                if *dashed {
                    line = line.dash_array(&[px(4.), px(3.)]);
                }
                line.move_to(position(px(0.), start));
                line.cubic_bezier_to(
                    position(width - px(7.), end),
                    position(width * 0.55, start),
                    position(width * 0.38, end),
                );
                let mut arrow = PathBuilder::stroke(px(1.5));
                arrow.move_to(position(width - px(8.), end));
                arrow.line_to(position(width - px(1.), end));
                arrow.move_to(position(width - px(6.), end - px(3.5)));
                arrow.line_to(position(width - px(1.), end));
                arrow.line_to(position(width - px(6.), end + px(3.5)));
                for path in [line, arrow] {
                    if let Some(path) = path.build().log_err() {
                        window.paint_path(path, color.color(cx).opacity(0.85));
                    }
                }
            }
        },
    )
    .flex_none()
    .w(rems(LINK_WIDTH))
    .h_full()
}

impl BeanExplorer {
    // A queued click can belong to an older render, even when the new graph reuses that node ID.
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

    fn source_button(
        &self,
        id: impl Into<ElementId>,
        label: &'static str,
        location: &Location,
        cx: &Context<Self>,
    ) -> Button {
        let location = location.clone();
        let file = file_line(&location);
        let tooltip = format!("{label} · {file}");
        Button::new(id, file)
            .label_size(LabelSize::Small)
            .color(Color::Accent)
            .start_icon(
                Icon::new(IconName::FileCode)
                    .color(Color::Muted)
                    .size(IconSize::Small),
            )
            .aria_label(tooltip.clone())
            .tooltip(Tooltip::text(tooltip))
            .tab_index(0_isize)
            .truncate(true)
            .on_click(self.current_click(cx, move |this, _, window, cx| {
                this.open(location.clone(), window, cx)
            }))
    }

    fn group_heading(
        &self,
        group: Group,
        title: &'static str,
        page: Page,
        total: usize,
        cx: &Context<Self>,
    ) -> Div {
        let range = page.range(total);
        let count = if total <= PREVIEW {
            total.to_string()
        } else {
            format!("{}–{}/{}", range.start + 1, range.end, total)
        };
        h_flex()
            .h_7()
            .min_w_0()
            .flex_shrink_0()
            .gap_1()
            .child(
                div().min_w_0().overflow_hidden().child(
                    Label::new(title)
                        .weight(FontWeight::MEDIUM)
                        .size(LabelSize::Small)
                        .truncate(),
                ),
            )
            .child(sublabel(count).flex_shrink_0())
            .when(total > PREVIEW, |row| {
                row.child(div().flex_1())
                    .when(page.expanded, |row| {
                        row.child(
                            icon_button(
                                ("bean-prev", group as usize),
                                if page.start == 0 {
                                    IconName::Dash
                                } else {
                                    IconName::ChevronLeft
                                },
                                if page.start == 0 {
                                    ui::t("Collapse")
                                } else {
                                    ui::t("Previous page")
                                },
                            )
                            .on_click(
                                self.current_click(cx, move |this, _, _, cx| {
                                    this.turn_page(group, total, false, cx)
                                }),
                            ),
                        )
                    })
                    .when(range.end < total, |row| {
                        row.child(
                            icon_button(
                                ("bean-next", group as usize),
                                if page.expanded {
                                    IconName::ChevronRight
                                } else {
                                    IconName::Plus
                                },
                                if page.expanded {
                                    ui::t("Next page")
                                } else {
                                    ui::t("Expand")
                                },
                            )
                            .on_click(
                                self.current_click(cx, move |this, _, _, cx| {
                                    this.turn_page(group, total, true, cx)
                                }),
                            ),
                        )
                    })
            })
    }

    fn side_nodes(
        &self,
        graph: &BeanGraph,
        edges: &[usize],
        outgoing: bool,
        cx: &Context<Self>,
    ) -> Div {
        v_flex()
            .flex_1()
            .min_w_0()
            .h_full()
            .justify_center()
            .when(edges.is_empty(), |column| {
                column.items_center().child(sublabel(
                    if graph.truncated || matches!(self.state, State::Indexed(_, true)) {
                        ui::t("Unknown")
                    } else if outgoing {
                        ui::t("No dependencies")
                    } else {
                        ui::t("No consumers")
                    },
                ))
            })
            .children(edges.iter().filter_map(|id| {
                let edge = graph.edges.get(*id)?;
                let injection = graph
                    .index
                    .beans
                    .get(edge.from)?
                    .injections
                    .get(edge.injection)?;
                let node = neighbor(edge, outgoing);
                let bean = node.and_then(|node| graph.index.beans.get(node));
                let (level, color) = confidence(edge.confidence);
                let detail = if injection.name.is_empty() {
                    level.to_owned()
                } else {
                    format!("{level} · {}", injection.name)
                };
                let name = bean
                    .map(|bean| bean.name.clone())
                    .unwrap_or_else(|| ui::t("Unresolved").to_owned());
                let label = format!(
                    "{}\n{detail} · {}",
                    bean.map(bean_label).unwrap_or_else(|| name.clone()),
                    reason(edge.reason)
                );
                let key = if outgoing {
                    "bean-dependency"
                } else {
                    "bean-consumer"
                };
                Some(
                    v_flex()
                        .w_full()
                        .min_w_0()
                        .h(rems(ROW_HEIGHT))
                        .justify_center()
                        .child(
                            ButtonLike::new((key, *id))
                                .style(ButtonStyle::Outlined)
                                .full_width()
                                .height(rems(CARD_HEIGHT).into())
                                .tab_index(0_isize)
                                .aria_label(label.clone())
                                .tooltip(Tooltip::text(label))
                                .child(
                                    v_flex()
                                        .w_full()
                                        .min_w_0()
                                        .overflow_hidden()
                                        .child(
                                            h_flex()
                                                .justify_center()
                                                .gap_1()
                                                .min_w_0()
                                                .when(edge.cycle, |row| {
                                                    row.child(
                                                        Icon::new(IconName::RotateCw)
                                                            .color(Color::Warning)
                                                            .size(IconSize::Small),
                                                    )
                                                })
                                                .child(
                                                    Label::new(name)
                                                        .weight(FontWeight::MEDIUM)
                                                        .truncate(),
                                                ),
                                        )
                                        .child(sublabel(detail).color(color)),
                                )
                                .when_some(node, |card, node| {
                                    card.on_click(
                                        self.current_click(cx, move |this, _, window, cx| {
                                            this.reveal(node, window, cx)
                                        }),
                                    )
                                })
                                .when(node.is_none(), |card| {
                                    let source = injection.location.clone();
                                    card.on_click(self.current_click(
                                        cx,
                                        move |this, _, window, cx| {
                                            this.open(source.clone(), window, cx)
                                        },
                                    ))
                                }),
                        ),
                )
            }))
    }

    fn diagram(&self, graph: &BeanGraph, selected: usize, bean: &Bean, cx: &Context<Self>) -> Div {
        let incoming = self.pages.visible(graph, selected, false);
        let outgoing = self.pages.visible(graph, selected, true);
        let rows = incoming.len().max(outgoing.len()).max(1);
        let heading = |element: Div| div().flex_1().min_w_0().child(element);
        let gutter = || div().flex_none().w(rems(LINK_WIDTH));
        let location = bean.location.clone();
        let label = format!("{}\n{}", ui::t("Go to Definition"), bean_label(bean));
        v_flex()
            .w_full()
            .min_w(rems(39.))
            .px_4()
            .pt_2()
            .pb_3()
            .flex_none()
            .child(
                h_flex()
                    .w_full()
                    .child(heading(self.group_heading(
                        Group::Consumers,
                        ui::t("Consumers"),
                        self.pages.consumers,
                        graph.incoming(selected).len(),
                        cx,
                    )))
                    .child(gutter())
                    .child(heading(
                        h_flex()
                            .justify_center()
                            .child(sublabel(ui::t("Selected bean"))),
                    ))
                    .child(gutter())
                    .child(heading(self.group_heading(
                        Group::Dependencies,
                        ui::t("Dependencies"),
                        self.pages.dependencies,
                        graph.outgoing(selected).len(),
                        cx,
                    ))),
            )
            .child(
                h_flex()
                    .w_full()
                    .h(rems(ROW_HEIGHT * rows as f32))
                    .child(self.side_nodes(graph, incoming, false, cx))
                    .child(connections(graph, incoming, false))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .rounded_md()
                            .bg(cx.theme().colors().element_selected)
                            .child(
                                ButtonLike::new("bean-center")
                                    .style(ButtonStyle::OutlinedCustom(
                                        cx.theme().colors().border_focused,
                                    ))
                                    .full_width()
                                    .height(rems(CARD_HEIGHT).into())
                                    .tab_index(0_isize)
                                    .aria_label(label.clone())
                                    .tooltip(Tooltip::text(label))
                                    .child(
                                        v_flex()
                                            .min_w_0()
                                            .w_full()
                                            .overflow_hidden()
                                            .child(
                                                Label::new(bean.name.clone())
                                                    .weight(FontWeight::SEMIBOLD)
                                                    .color(Color::Accent)
                                                    .truncate(),
                                            )
                                            .child(sublabel(bean.module.clone())),
                                    )
                                    .on_click(self.current_click(
                                        cx,
                                        move |this, _, window, cx| {
                                            this.open(location.clone(), window, cx)
                                        },
                                    )),
                            ),
                    )
                    .child(connections(graph, outgoing, true))
                    .child(self.side_nodes(graph, outgoing, true, cx)),
            )
    }
}

impl BeanExplorer {
    fn edge_detail(&self, graph: &BeanGraph, edge_id: usize, cx: &Context<Self>) -> Option<Div> {
        let edge = graph.edges.get(edge_id)?;
        let owner = graph.index.beans.get(edge.from)?;
        let injection = owner.injections.get(edge.injection)?;
        let candidate = edge.to.and_then(|id| graph.index.beans.get(id));
        let (level, color) = confidence(edge.confidence);
        let mut facts = vec![
            site_label(graph.site(edge_id)).to_owned(),
            injection.ty.clone(),
        ];
        for annotation in injection
            .annotations
            .iter()
            .filter(|annotation| !annotation.meta)
        {
            if let Some(name @ ("Autowired" | "Inject" | "Resource" | "Lazy")) =
                annotation.ty.rsplit('.').next()
            {
                facts.push(format!("@{name}"));
            }
        }
        if !injection.qualifiers.is_empty() {
            facts.push(format!("@Qualifier({})", injection.qualifiers.join(", ")));
        }
        if edge.cycle {
            facts.push(ui::t("Cycle").to_owned());
        }
        let source = format!("{}.{}", owner.name, injection.name);
        let detail = facts.join(" · ");
        let explanation = format!("{level} · {}", reason(edge.reason));
        Some(
            v_flex()
                .min_w_0()
                .w_full()
                .gap_0p5()
                .py_1p5()
                .border_t_1()
                .border_color(cx.theme().colors().border_variant)
                .child(
                    h_flex()
                        .min_w_0()
                        .gap_1()
                        .flex_wrap()
                        .child(
                            Button::new(("injection", edge_id), source.clone())
                                .truncate(true)
                                .tab_index(0_isize)
                                .aria_label(format!("{} · {source}", ui::t("Go to injection")))
                                .tooltip(Tooltip::text(format!(
                                    "{source}\n{}",
                                    file_line(&injection.location)
                                )))
                                .on_click(self.current_click(cx, {
                                    let location = injection.location.clone();
                                    move |this, _, window, cx| {
                                        this.open(location.clone(), window, cx)
                                    }
                                })),
                        )
                        .child(
                            Icon::new(IconName::ArrowRight)
                                .size(IconSize::Small)
                                .color(Color::Muted),
                        )
                        .when_some(candidate, |row, candidate| {
                            row.child(
                                Button::new(("candidate", edge_id), candidate.name.clone())
                                    .color(Color::Accent)
                                    .truncate(true)
                                    .tab_index(0_isize)
                                    .aria_label(format!(
                                        "{} · {}",
                                        ui::t("Go to Definition"),
                                        candidate.name
                                    ))
                                    .tooltip(Tooltip::text(bean_label(candidate)))
                                    .on_click(self.current_click(cx, {
                                        let location = candidate.location.clone();
                                        move |this, _, window, cx| {
                                            this.open(location.clone(), window, cx)
                                        }
                                    })),
                            )
                        })
                        .when(candidate.is_none(), |row| {
                            row.child(sublabel(ui::t("Unresolved")))
                        })
                        .child(div().flex_1())
                        .child(sublabel(explanation).color(color)),
                )
                .child(
                    h_flex()
                        .w_full()
                        .min_w_0()
                        .gap_2()
                        .pl_1()
                        .child(
                            div()
                                .id(("injection-detail", edge_id))
                                .flex_1()
                                .min_w_0()
                                .overflow_hidden()
                                .tooltip(Tooltip::text(detail.clone()))
                                .child(sublabel(detail)),
                        )
                        .child(self.source_button(
                            ("injection-file", edge_id),
                            ui::t("Go to injection"),
                            &injection.location,
                            cx,
                        )),
                ),
        )
    }

    fn details(
        &self,
        graph: &BeanGraph,
        selected: usize,
        bean: &Bean,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let Some(node) = graph.nodes.get(selected) else {
            return div();
        };
        let (state, color) = availability(node.availability);
        let mut facts = vec![
            origin_label(node.origin).to_owned(),
            bean.module.clone(),
            bean.ty.clone(),
        ];
        if bean.primary {
            facts.push("@Primary".to_owned());
        }
        if !bean.qualifiers.is_empty() {
            facts.push(format!("@Qualifier({})", bean.qualifiers.join(", ")));
        }
        if !bean.aliases.is_empty() {
            facts.push(format!("{} {}", ui::t("Alias"), bean.aliases.join(", ")));
        }
        if bean.test {
            facts.push(ui::t("Test sources").to_owned());
        }
        let summary = facts.join("  ·  ");
        let configuration = node.configuration.and_then(|id| graph.index.beans.get(id));
        let mut body = v_flex().w_full().min_w_0().flex_none().child(
            v_flex()
                .px_4()
                .pt_3()
                .pb_1()
                .w_full()
                .min_w_0()
                .gap_1()
                .child(
                    h_flex()
                        .min_w_0()
                        .gap_2()
                        .flex_wrap()
                        .child(
                            Label::new(bean.name.clone())
                                .size(LabelSize::Large)
                                .weight(FontWeight::SEMIBOLD)
                                .truncate(),
                        )
                        .when(
                            !node.conditions.is_empty()
                                || node.availability != Availability::Included,
                            |row| row.child(sublabel(state).color(color)),
                        )
                        .when(node.origin == Origin::FactoryBean, |row| {
                            row.child(
                                sublabel(reason(Reason::FactoryProduct)).color(Color::Warning),
                            )
                        })
                        .child(div().flex_1())
                        .child(self.source_button(
                            "bean-definition",
                            ui::t("Go to Definition"),
                            &bean.location,
                            cx,
                        )),
                )
                .child(
                    div()
                        .id("bean-summary")
                        .min_w_0()
                        .w_full()
                        .overflow_hidden()
                        .tooltip(Tooltip::text(summary.clone()))
                        .child(sublabel(summary)),
                )
                .when_some(configuration, |column, owner| {
                    column.child(
                        h_flex()
                            .gap_2()
                            .flex_wrap()
                            .child(sublabel(ui::t("Configuration class")))
                            .child(
                                Label::new(owner.name.clone())
                                    .size(LabelSize::Small)
                                    .truncate(),
                            )
                            .child(self.source_button(
                                "bean-configuration",
                                ui::t("Go to configuration"),
                                &owner.location,
                                cx,
                            )),
                    )
                }),
        );
        if let Some(cycle) = node.cycle.and_then(|id| graph.cycles.get(id)) {
            let title = if cycle.possible {
                ui::t("Possible dependency cycle")
            } else {
                ui::t("Static dependency cycle")
            };
            let page = self.pages.cycle;
            let total = cycle.members.len();
            body = body.child(
                v_flex()
                    .px_4()
                    .py_1()
                    .mt_2()
                    .bg(cx.theme().status().warning.opacity(0.08))
                    .child(
                        h_flex()
                            .gap_2()
                            .child(
                                Icon::new(IconName::RotateCw)
                                    .size(IconSize::Small)
                                    .color(Color::Warning),
                            )
                            .child(self.group_heading(Group::Cycle, title, page, total, cx)),
                    )
                    .child(h_flex().min_w_0().flex_wrap().gap_1().children(
                        page.range(total).filter_map(|position| {
                            let id = *cycle.members.get(position)?;
                            let member = graph.index.beans.get(id)?;
                            Some(
                                Button::new(("bean-cycle", id), member.name.clone())
                                    .truncate(true)
                                    .label_size(LabelSize::Small)
                                    .tab_index(0_isize)
                                    .toggle_state(id == selected)
                                    .tooltip(Tooltip::text(bean_label(member)))
                                    .on_click(
                                        self.current_click(cx, move |this, _, window, cx| {
                                            this.reveal(id, window, cx)
                                        }),
                                    ),
                            )
                        }),
                    )),
            );
        }
        body = body.child(
            div()
                .id("bean-diagram")
                .flex_none()
                .w_full()
                .min_w_0()
                .overflow_x_scroll()
                .child(self.diagram(graph, selected, bean, cx))
                .custom_scrollbars(Scrollbars::new(ScrollAxes::Horizontal), window, cx),
        );
        if !node.conditions.is_empty() {
            let page = self.pages.conditions;
            let total = node.conditions.len();
            body = body.child(
                v_flex()
                    .px_4()
                    .pb_2()
                    .w_full()
                    .min_w_0()
                    .child(self.group_heading(
                        Group::Conditions,
                        ui::t("Conditions"),
                        page,
                        total,
                        cx,
                    ))
                    .children(page.range(total).filter_map(|index| {
                        let condition = node.conditions.get(index)?;
                        let (state, color) = availability(condition.state);
                        Some(
                            h_flex()
                                .min_w_0()
                                .w_full()
                                .gap_2()
                                .min_h_6()
                                .child(sublabel(state).color(color).flex_shrink_0())
                                .child(
                                    div()
                                        .id(("bean-condition-name", index))
                                        .flex_1()
                                        .min_w_0()
                                        .overflow_hidden()
                                        .tooltip(Tooltip::text(condition.name.clone()))
                                        .child(
                                            sublabel(condition.name.clone()).color(Color::Default),
                                        ),
                                )
                                .when_some(condition.location.as_ref(), |row, location| {
                                    row.child(self.source_button(
                                        ("bean-condition", index),
                                        ui::t("Go to configuration"),
                                        location,
                                        cx,
                                    ))
                                }),
                        )
                    })),
            );
        }
        let incoming = self.pages.visible(graph, selected, false);
        let outgoing = self.pages.visible(graph, selected, true);
        if !incoming.is_empty() || !outgoing.is_empty() {
            let edges = outgoing
                .iter()
                .chain(incoming.iter().filter(|id| !outgoing.contains(id)));
            body = body.child(
                v_flex()
                    .px_4()
                    .pb_3()
                    .w_full()
                    .min_w_0()
                    .child(
                        h_flex()
                            .gap_2()
                            .h_7()
                            .child(
                                Label::new(ui::t("Injection points"))
                                    .weight(FontWeight::MEDIUM)
                                    .size(LabelSize::Small),
                            )
                            .when(self.sites.is_some(), |row| {
                                row.child(sublabel(ui::t("Loading…")))
                            })
                            .when(self.sites_failed, |row| {
                                row.child(
                                    sublabel(ui::t("Some injection sites are unknown"))
                                        .color(Color::Warning),
                                )
                            }),
                    )
                    .children(edges.filter_map(|id| self.edge_detail(graph, *id, cx))),
            );
        }
        body
    }

    fn tree_menu(&self, cx: &Context<Self>) -> impl IntoElement + use<> {
        let project = self.project.read(cx);
        let trees = project
            .visible_worktrees(cx)
            .map(|tree| {
                let tree = tree.read(cx);
                (tree.id(), tree.root_name().to_string())
            })
            .collect::<Vec<_>>();
        let selected = self.tree;
        let label = trees
            .iter()
            .find(|(tree, _)| Some(*tree) == selected)
            .map(|(_, name)| name.clone())
            .unwrap_or_else(|| ui::t("Choose worktree").to_owned());
        let owner = cx.weak_entity();
        PopoverMenu::new("bean-worktree-menu")
            .trigger_with_tooltip(
                Button::new("bean-worktree", label.clone())
                    .start_icon(
                        Icon::new(IconName::Folder)
                            .size(IconSize::Small)
                            .color(Color::Muted),
                    )
                    .end_icon(Icon::new(IconName::ChevronDown).size(IconSize::XSmall))
                    .label_size(LabelSize::Small)
                    .tab_index(0_isize)
                    .truncate(true)
                    .disabled(trees.is_empty()),
                Tooltip::text(label),
            )
            .menu(move |window, cx| {
                Some(ContextMenu::build(window, cx, |mut menu, _, _| {
                    for (tree, name) in &trees {
                        let tree = *tree;
                        let owner = owner.clone();
                        menu = menu.toggleable_entry(
                            name.clone(),
                            Some(tree) == selected,
                            IconPosition::End,
                            None,
                            move |window, cx| {
                                owner
                                    .update(cx, |this, cx| this.show(Some(tree), None, window, cx))
                                    .log_err();
                            },
                        );
                    }
                    menu
                }))
            })
    }

    fn filter_menu(&self, cx: &Context<Self>) -> impl IntoElement + use<> {
        let owner = cx.weak_entity();
        let selected = self.filter;
        PopoverMenu::new("bean-filter-menu")
            .trigger(
                Button::new("bean-filter", filter_label(selected))
                    .start_icon(Icon::new(IconName::Filter).size(IconSize::Small).color(
                        if selected == Filter::All {
                            Color::Muted
                        } else {
                            Color::Accent
                        },
                    ))
                    .end_icon(Icon::new(IconName::ChevronDown).size(IconSize::XSmall))
                    .label_size(LabelSize::Small)
                    .tab_index(0_isize),
            )
            .menu(move |window, cx| {
                Some(ContextMenu::build(window, cx, |mut menu, _, _| {
                    for filter in [
                        Filter::All,
                        Filter::Cycles,
                        Filter::Uncertain,
                        Filter::Factories,
                        Filter::Conditional,
                    ] {
                        let owner = owner.clone();
                        menu = menu.toggleable_entry(
                            filter_label(filter),
                            filter == selected,
                            IconPosition::End,
                            None,
                            move |_, cx| {
                                owner
                                    .update(cx, |this, cx| {
                                        this.filter = filter;
                                        this.search(None, cx);
                                    })
                                    .log_err();
                            },
                        );
                    }
                    menu
                }))
            })
    }

    fn sidebar(&self, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let count = self
            .graph
            .as_ref()
            .map(|graph| graph.nodes.len())
            .unwrap_or_default();
        let list = uniform_list(
            "spring-bean-list",
            self.matches.len(),
            cx.processor(|this, range: Range<usize>, window, cx| {
                range
                    .filter_map(|row| {
                        let graph = this.graph.as_ref()?;
                        let id = *this.matches.get(row)?;
                        let bean = graph.index.beans.get(id)?;
                        let node = graph.nodes.get(id)?;
                        let selected = Some(row) == this.selected_row;
                        let label = bean_label(bean);
                        let (icon, color) = if node.cycle.is_some() {
                            (IconName::RotateCw, Color::Warning)
                        } else if bean.factory {
                            (IconName::Code, Color::Muted)
                        } else {
                            (IconName::Box, Color::Muted)
                        };
                        Some(
                            ListItem::new(("spring-bean", id))
                                .inset(true)
                                .rounded()
                                .height(rems(3.25))
                                .aria_role(gpui::Role::Button)
                                .aria_label(label.clone())
                                .tooltip(Tooltip::text(label))
                                .toggle_state(selected)
                                .when(selected && this.focus.is_focused(window), |entry| {
                                    entry.aria_active_descendant()
                                })
                                .start_slot(
                                    Icon::new(icon).size(IconSize::Small).color(if selected {
                                        Color::Accent
                                    } else {
                                        color
                                    }),
                                )
                                .child(
                                    v_flex()
                                        .flex_1()
                                        .min_w_0()
                                        .overflow_hidden()
                                        .child(
                                            Label::new(bean.name.clone())
                                                .weight(FontWeight::MEDIUM)
                                                .truncate(),
                                        )
                                        .child(sublabel(format!(
                                            "{} · {}",
                                            bean.ty.rsplit('.').next().unwrap_or(&bean.ty),
                                            bean.module,
                                        ))),
                                )
                                .on_click(this.current_click(cx, {
                                    let location = bean.location.clone();
                                    move |this, event, window, cx| {
                                        this.focus.focus(window, cx);
                                        if event.click_count() == 2 {
                                            this.open(location.clone(), window, cx);
                                        } else if !selected {
                                            this.select_row(row, cx);
                                        }
                                    }
                                })),
                        )
                    })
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
                panel.w_full().h(rems(11.5)).border_b_1()
            })
            .when(!self.compact, |panel| {
                panel.h_full().w(rems(17.)).min_w(px(220.)).border_r_1()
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
                    .child(
                        h_flex()
                            .gap_1()
                            .justify_between()
                            .child(self.filter_menu(cx))
                            .child(sublabel(format!("{} / {count}", self.matches.len()))),
                    ),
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

impl BeanExplorer {
    fn key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if event.keystroke.modifiers.modified() {
            return;
        }
        let key = event.keystroke.key.as_str();
        let searching = self
            .search_field
            .focus_handle(cx)
            .contains_focused(window, cx);
        if key == "escape" {
            if !self.focus.is_focused(window) {
                self.focus.focus(window, cx);
            } else if self.show_scenario {
                self.show_scenario = false;
            } else if !self.query.is_empty() || self.filter != Filter::All {
                self.reset_query(window, cx);
                self.search(None, cx);
            } else {
                return;
            }
        } else if !self.focus.is_focused(window) && !searching {
            if key == "enter"
                && (self.profiles.focus_handle(cx).contains_focused(window, cx)
                    || self
                        .properties
                        .focus_handle(cx)
                        .contains_focused(window, cx))
            {
                self.apply(cx);
            } else {
                return;
            }
        } else {
            match key {
                "/" if !searching => self.search_field.focus_handle(cx).focus(window, cx),
                "up" | "down" | "home" | "end" if !self.matches.is_empty() => {
                    let row = match key {
                        "up" => self.selected_row.unwrap_or_default().saturating_sub(1),
                        "down" => self
                            .selected_row
                            .map_or(0, |row| (row + 1).min(self.matches.len() - 1)),
                        "home" if !searching => 0,
                        "end" if !searching => self.matches.len() - 1,
                        _ => return,
                    };
                    if Some(row) != self.selected_row {
                        self.select_row(row, cx);
                    }
                }
                "enter" => {
                    if let Some(bean) = self
                        .selected()
                        .and_then(|id| self.graph.as_ref()?.index.beans.get(id))
                    {
                        self.open(bean.location.clone(), window, cx);
                    }
                }
                "left" | "right" if !searching => {
                    let outgoing = key == "right";
                    if let (Some(graph), Some(node)) = (&self.graph, self.selected())
                        && let Some(id) = self
                            .pages
                            .visible(graph, node, outgoing)
                            .iter()
                            .find_map(|edge| neighbor(graph.edges.get(*edge)?, outgoing))
                    {
                        self.reveal(id, window, cx);
                    }
                }
                _ => return,
            }
        }
        cx.stop_propagation();
        cx.notify();
    }

    fn message(&self) -> &'static str {
        if self.tree.is_none() {
            return ui::t("Choose a worktree to explore Spring beans");
        }
        match &self.state {
            State::Message(message) => message,
            State::Stale => ui::t("Spring results are out of date"),
            State::Configure => ui::t("Set lsp.spring-boot.settings.server_jar or select a JAR"),
            State::Failed => ui::t("Spring Tools failed"),
            State::Indexed(..) => match &self.graph {
                None if self.loading.is_some() => ui::t("Building bean graph…"),
                None => ui::t("Could not build the bean graph"),
                Some(_) if self.searching.is_some() => ui::t("Searching…"),
                Some(graph) if graph.nodes.is_empty() => ui::t("No Spring beans found"),
                Some(_) if !self.matches.is_empty() => ui::t("Selection has no unique Spring bean"),
                Some(_) => ui::t("No matches"),
            },
        }
    }

    fn empty(&self, cx: &Context<Self>) -> Div {
        v_flex()
            .flex_1()
            .min_w_0()
            .p_3()
            .gap_2()
            .items_center()
            .justify_center()
            .child(
                Icon::new(IconName::GitGraph)
                    .size(IconSize::Custom(rems(1.5)))
                    .color(Color::Muted),
            )
            .child(
                Label::new(self.message())
                    .color(Color::Muted)
                    .text_center()
                    .line_clamp(3),
            )
            .when(
                matches!(self.state, State::Configure | State::Failed),
                |column| {
                    column.child(
                        Button::new("bean-select-spring", ui::t("Select Spring Tools JAR"))
                            .tab_index(0_isize)
                            .style(ButtonStyle::Outlined)
                            .on_click(|_, window, cx| {
                                window.dispatch_action(Box::new(SelectSpringLanguageServer), cx)
                            }),
                    )
                },
            )
            .when(matches!(self.state, State::Failed), |column| {
                column.child(
                    Button::new("bean-retry-spring", ui::t("Retry"))
                        .tab_index(0_isize)
                        .on_click(cx.listener(|this, _, _, cx| {
                            if let Some(tree) = this.tree {
                                this.project.update(cx, |project, cx| {
                                    project.restart_spring_tools(tree, cx)
                                });
                                this.sync(cx);
                            }
                        })),
                )
            })
            .when(
                self.searching.is_none() && (!self.query.is_empty() || self.filter != Filter::All),
                |column| {
                    column.child(
                        Button::new("bean-reset-search", ui::t("Clear filters"))
                            .tab_index(0_isize)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.reset_query(window, cx);
                                this.search(None, cx);
                            })),
                    )
                },
            )
    }

    fn scenario_form(&self, cx: &Context<Self>) -> Div {
        v_flex()
            .w_full()
            .min_w_0()
            .px_3()
            .py_2()
            .gap_1()
            .flex_none()
            .border_b_1()
            .border_color(cx.theme().colors().border_variant)
            .child(
                h_flex()
                    .items_end()
                    .gap_2()
                    .flex_wrap()
                    .child(div().flex_1().min_w(px(192.)).child(self.profiles.clone()))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(192.))
                            .child(self.properties.clone()),
                    )
                    .child(
                        Button::new("bean-apply", ui::t("Apply"))
                            .style(ButtonStyle::Filled)
                            .size(ButtonSize::Large)
                            .tab_index(0_isize)
                            .on_click(cx.listener(|this, _, _, cx| this.apply(cx))),
                    )
                    .child(
                        Button::new("bean-reset", ui::t("Reset"))
                            .tab_index(0_isize)
                            .size(ButtonSize::Large)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.profiles.read(cx).editor().clone().clear(window, cx);
                                this.properties.read(cx).editor().clone().clear(window, cx);
                                this.apply(cx);
                            })),
                    ),
            )
            .when(self.invalid_scenario, |column| {
                column.child(
                    Label::new(ui::t(
                        "Check profiles and use non-sensitive key=value or !key entries.",
                    ))
                    .size(LabelSize::Small)
                    .color(Color::Error)
                    .line_clamp(2),
                )
            })
    }

    fn toolbar(&self, cx: &Context<Self>) -> Div {
        let simulated = self.scenario != Scenario::default();
        let partial = matches!(self.state, State::Indexed(_, true))
            || self.graph.as_ref().is_some_and(|graph| graph.truncated);
        h_flex()
            .w_full()
            .min_w_0()
            .flex_none()
            .gap_2()
            .px_2()
            .py_1()
            .flex_wrap()
            .border_b_1()
            .border_color(cx.theme().colors().border)
            .child(
                div()
                    .min_w_0()
                    .max_w(rems(16.))
                    .overflow_hidden()
                    .child(self.tree_menu(cx)),
            )
            .child(sublabel(ui::t("Static candidates")))
            .when(partial, |row| {
                row.child(sublabel(ui::t("Partial Spring index")).color(Color::Warning))
            })
            .when(self.open_failed, |row| {
                row.child(sublabel(ui::t("Could not open Spring source")).color(Color::Error))
            })
            .when(self.navigation.is_some(), |row| {
                row.child(sublabel(ui::t("Opening Spring source…")))
            })
            .child(div().flex_1())
            .child(
                Button::new(
                    "bean-scenario",
                    if simulated {
                        ui::t("Simulation active")
                    } else {
                        ui::t("Simulate conditions")
                    },
                )
                .start_icon(Icon::new(IconName::Settings).size(IconSize::Small))
                .end_icon(
                    Icon::new(if self.show_scenario {
                        IconName::ChevronUp
                    } else {
                        IconName::ChevronDown
                    })
                    .size(IconSize::XSmall),
                )
                .aria_expanded(self.show_scenario)
                .tab_index(0_isize)
                .label_size(LabelSize::Small)
                .toggle_state(self.show_scenario || simulated)
                .on_click(cx.listener(|this, _, window, cx| {
                    this.show_scenario = !this.show_scenario;
                    if this.show_scenario {
                        this.profiles.focus_handle(cx).focus(window, cx);
                    }
                    cx.notify();
                })),
            )
            .child(
                icon_button("bean-refresh", IconName::RotateCw, ui::t("Refresh")).on_click(
                    cx.listener(|this, _, _, cx| {
                        this.remember_selection();
                        this.reload(cx);
                    }),
                ),
            )
    }
}

impl Render for BeanExplorer {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let compact = self.compact;
        let owner = cx.entity();
        let detail = if let Some(graph) = &self.graph
            && let Some(selected) = self.selected()
            && let Some(bean) = graph.index.beans.get(selected)
        {
            v_flex()
                .id("bean-details")
                .min_w_0()
                .min_h_0()
                .flex_1()
                .overflow_y_scroll()
                .track_scroll(&self.detail_scroll)
                .child(self.details(graph, selected, bean, window, cx))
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
            .key_context("SpringBeanExplorer")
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
            .when(self.show_scenario, |root| {
                root.child(self.scenario_form(cx))
            })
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

impl Focusable for BeanExplorer {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl EventEmitter<()> for BeanExplorer {}

impl Item for BeanExplorer {
    type Event = ();

    fn deactivated(&mut self, _: &mut Window, _: &mut Context<Self>) {
        self.navigation = None;
    }

    fn tab_content_text(&self, _: usize, _: &App) -> SharedString {
        ui::t("Spring Bean Explorer").into()
    }

    fn tab_icon(&self, _: &Window, _: &App) -> Option<Icon> {
        Some(Icon::new(IconName::GitGraph))
    }

    fn show_toolbar(&self) -> bool {
        false
    }
}

#[cfg(any(test, feature = "test-support"))]
pub enum Drive {
    Select(usize),
    Search(String),
    Filter(Filter),
    Apply(String, String),
    Expand(bool),
    Follow(usize),
    Definition,
    Injection(usize),
    Configuration,
    Synthetic(Arc<BeanGraph>),
    Refresh,
}

#[cfg(any(test, feature = "test-support"))]
pub struct Snapshot {
    pub graph: Arc<BeanGraph>,
    pub selected: Option<usize>,
    pub matches: usize,
    pub incoming: Vec<usize>,
    pub outgoing: Vec<usize>,
}

#[cfg(any(test, feature = "test-support"))]
fn item(workspace: &Workspace, cx: &App) -> anyhow::Result<Entity<BeanExplorer>> {
    use anyhow::Context as _;
    workspace
        .item_of_type::<BeanExplorer>(cx)
        .context("Spring Bean Explorer is not open")
}

#[cfg(any(test, feature = "test-support"))]
pub fn ready(workspace: &Workspace, cx: &App) -> anyhow::Result<Option<Snapshot>> {
    let item = item(workspace, cx)?;
    let this = item.read(cx);
    anyhow::ensure!(!this.open_failed, "Could not open Spring source");
    anyhow::ensure!(!this.invalid_scenario, "Invalid condition scenario");
    if this.loading.is_some()
        || this.searching.is_some()
        || this.sites.is_some()
        || !this.is_current(cx)
    {
        return Ok(None);
    }
    let Some(graph) = this.graph.clone() else {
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
    let selected = this.selected();
    let visible = |outgoing| {
        selected
            .map(|node| this.pages.visible(&graph, node, outgoing).to_vec())
            .unwrap_or_default()
    };
    Ok(Some(Snapshot {
        selected,
        matches: this.matches.len(),
        incoming: visible(false),
        outgoing: visible(true),
        graph,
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
            Drive::Synthetic(graph) => {
                this.invalidate(cx);
                this.source = None;
                this.reset_query(window, cx);
                this.clear_scenario(window, cx);
                this.synthetic = true;
                this.state = State::Indexed(graph.index.clone(), false);
                this.graph = Some(graph);
                this.search(Some(0), cx);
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
                this.query = query;
                this.search(None, cx);
            }
            Drive::Filter(filter) => {
                this.filter = filter;
                this.search(None, cx);
            }
            Drive::Apply(profiles, properties) => {
                ensure!(
                    !this.synthetic,
                    "Cannot evaluate conditions on a rendering fixture"
                );
                this.show_scenario = true;
                this.profiles
                    .read(cx)
                    .editor()
                    .clone()
                    .set_text(&profiles, window, cx);
                this.properties
                    .read(cx)
                    .editor()
                    .clone()
                    .set_text(&properties, window, cx);
                this.apply(cx);
                ensure!(!this.invalid_scenario, "Invalid condition scenario");
            }
            Drive::Select(id) => {
                ensure!(this.is_current(cx), "Spring graph has changed");
                let row = this
                    .matches
                    .iter()
                    .position(|node| *node == id)
                    .context("Bean is not in the filtered list")?;
                this.select_row(row, cx);
            }
            command => {
                ensure!(this.is_current(cx), "Spring graph has changed");
                let graph = this.graph.clone().context("Spring graph is not ready")?;
                let id = this.selected().context("No selected bean")?;
                let node = graph.nodes.get(id).context("Unknown bean")?;
                let incoming = this.pages.visible(&graph, id, false);
                let outgoing = this.pages.visible(&graph, id, true);
                let location = match command {
                    Drive::Expand(outgoing) => {
                        let (group, total) = if outgoing {
                            (Group::Dependencies, graph.outgoing(id).len())
                        } else {
                            (Group::Consumers, graph.incoming(id).len())
                        };
                        this.turn_page(group, total, true, cx);
                        return Ok(());
                    }
                    Drive::Follow(edge) | Drive::Injection(edge) => {
                        ensure!(
                            incoming.contains(&edge) || outgoing.contains(&edge),
                            "Edge is not visible"
                        );
                        let relation = graph.edges.get(edge).context("Unknown edge")?;
                        if matches!(command, Drive::Follow(_)) {
                            let neighbor = neighbor(relation, outgoing.contains(&edge))
                                .context("Unresolved candidate")?;
                            this.reveal(neighbor, window, cx);
                            return Ok(());
                        }
                        graph
                            .index
                            .beans
                            .get(relation.from)
                            .and_then(|owner| owner.injections.get(relation.injection))
                            .map(|site| &site.location)
                    }
                    Drive::Definition => graph.index.beans.get(id).map(|bean| &bean.location),
                    Drive::Configuration => node
                        .configuration
                        .and_then(|index| graph.index.beans.get(index))
                        .map(|bean| &bean.location),
                    _ => anyhow::bail!("Unknown bean graph command"),
                }
                .context("No source location")?;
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
        cx.set_state("/*😀*/ class «Serviceˇ» {}");
        cx.run_until_parked();
        cx.dispatch_action(ShowSpringBeanGraph);
        cx.run_until_parked();
        cx
    }

    fn run(cx: &mut EditorLspTestContext, command: Drive) -> Snapshot {
        cx.update_workspace(|workspace, window, cx| drive(workspace, command, window, cx))
            .expect("graph action");
        cx.run_until_parked();
        snapshot(cx)
    }

    fn snapshot(cx: &mut EditorLspTestContext) -> Snapshot {
        cx.update_workspace(|workspace, _, cx| ready(workspace, cx))
            .expect("no graph error")
            .expect("ready graph")
    }

    #[gpui::test]
    async fn spring_bean_explorer_reuses_the_item_and_reads_the_selection_start(
        cx: &mut TestAppContext,
    ) {
        let mut cx = explorer(cx).await;
        let item = cx.update_workspace(|workspace, _, cx| {
            let item = item(workspace, cx).expect("explorer");
            let explorer = item.read(cx);
            assert!(matches!(explorer.state, State::Message(_)));
            assert_eq!(
                explorer.source.as_ref().map(|source| source.range.start),
                Some(lsp::Position::new(
                    0,
                    "/*😀*/ class ".encode_utf16().count() as u32
                ))
            );
            item
        });
        cx.dispatch_action(ShowSpringBeanGraph);
        cx.run_until_parked();
        cx.update_workspace(|workspace, _, cx| {
            assert_eq!(workspace.items_of_type::<BeanExplorer>(cx).count(), 1);
            assert_eq!(workspace.active_item_as::<BeanExplorer>(cx), Some(item));
        });
    }

    #[gpui::test]
    async fn spring_bean_graph_pages_reveal_candidates_and_support_keyboard_navigation(
        cx: &mut TestAppContext,
    ) {
        let mut cx = explorer(cx).await;
        let initial = run(&mut cx, Drive::Synthetic(BeanGraph::synthetic(64)));
        assert_eq!(initial.selected, Some(0));
        assert_eq!(initial.outgoing.len(), PREVIEW);
        let expanded = run(&mut cx, Drive::Expand(true));
        assert_eq!(expanded.outgoing.len(), PAGE_SIZE);
        let next = run(&mut cx, Drive::Expand(true));
        assert_eq!(next.outgoing.len(), PAGE_SIZE);
        assert!(
            next.outgoing
                .iter()
                .all(|edge| !expanded.outgoing.contains(edge))
        );
        let edge = *next.outgoing.first().expect("visible dependency");
        let candidate = run(&mut cx, Drive::Follow(edge));
        assert_eq!(
            candidate.selected,
            next.graph.edges.get(edge).and_then(|edge| edge.to)
        );
        assert!(candidate.incoming.contains(&edge));
        let consumer = run(&mut cx, Drive::Follow(edge));
        assert_eq!(consumer.selected, initial.selected);
        assert_eq!(consumer.outgoing, initial.outgoing);
        cx.simulate_keystrokes("down");
        assert_eq!(snapshot(&mut cx).selected, Some(1));
        cx.simulate_keystrokes("left");
        assert_eq!(snapshot(&mut cx).selected, Some(0));
        cx.simulate_keystrokes("end");
        assert_eq!(snapshot(&mut cx).selected, Some(63));
    }

    #[gpui::test]
    async fn spring_bean_graph_does_not_substitute_the_first_bean_for_a_missed_selection(
        cx: &mut TestAppContext,
    ) {
        let mut cx = explorer(cx).await;
        let graph = BeanGraph::synthetic(32);
        let initial = run(&mut cx, Drive::Synthetic(graph.clone()));
        assert_eq!(initial.selected, Some(0));
        cx.update_workspace(|workspace, _, cx| {
            item(workspace, cx)
                .expect("explorer")
                .update(cx, |this, cx| {
                    let mut source = graph.index.beans.get(4).expect("bean").location.clone();
                    source.range = Default::default();
                    this.source = Some(source);
                    this.search(None, cx);
                });
        });
        cx.run_until_parked();
        let missed = snapshot(&mut cx);
        assert_eq!(missed.selected, None);
        assert_eq!(missed.matches, 32);
        assert!(missed.incoming.is_empty() && missed.outgoing.is_empty());
        cx.simulate_keystrokes("down");
        assert_eq!(snapshot(&mut cx).selected, Some(0));
    }

    #[gpui::test]
    async fn spring_bean_graph_restores_a_location_only_after_a_fresh_query(
        cx: &mut TestAppContext,
    ) {
        let mut cx = explorer(cx).await;
        run(&mut cx, Drive::Synthetic(BeanGraph::synthetic(32)));
        let before = run(&mut cx, Drive::Select(17));
        let fresh = BeanGraph::synthetic(24);
        cx.update_workspace(|workspace, _, cx| {
            item(workspace, cx)
                .expect("explorer")
                .update(cx, |this, cx| {
                    this.remember_selection();
                    this.invalidate(cx);
                    assert!(this.graph.is_none());
                    assert!(this.matches.is_empty());
                    assert!(this.selected().is_none());
                    assert!(this.navigation.is_none());
                    this.synthetic = true;
                    this.state = State::Indexed(fresh.index.clone(), false);
                    this.graph = Some(fresh);
                    this.search(None, cx);
                    assert!(this.selected().is_none());
                });
        });
        cx.run_until_parked();
        let after = snapshot(&mut cx);
        assert!(!Arc::ptr_eq(&before.graph, &after.graph));
        assert_eq!(after.matches, 24);
        assert_eq!(after.selected, Some(17));
    }

    #[gpui::test]
    async fn spring_bean_graph_navigation_reactivates_the_editor(cx: &mut TestAppContext) {
        let mut cx = explorer(cx).await;
        let location = cx.multibuffer(|buffer, cx| {
            let buffer = buffer.as_singleton().expect("Java editor");
            let document = buffer.read(cx);
            project::Location {
                range: document.anchor_before(0)..document.anchor_after(2),
                buffer,
            }
        });
        cx.update_workspace(|workspace, window, cx| {
            item(workspace, cx)
                .expect("explorer")
                .update(cx, |this, cx| {
                    this.navigate(Task::ready(Ok(location)), window, cx);
                });
        });
        cx.run_until_parked();
        cx.update_workspace(|workspace, _, cx| {
            let (_, source) = editor_source(workspace, cx).expect("active editor");
            assert_eq!(source.range.start, lsp::Position::new(0, 0));
        });
    }

    #[gpui::test]
    async fn spring_bean_graph_only_accepts_the_latest_query_and_index(cx: &mut TestAppContext) {
        let mut cx = explorer(cx).await;
        run(&mut cx, Drive::Synthetic(BeanGraph::synthetic(1001)));
        let cycles = run(&mut cx, Drive::Filter(Filter::Cycles));
        assert!(cycles.matches > 0);
        let empty = run(&mut cx, Drive::Filter(Filter::Factories));
        assert_eq!(empty.selected, None);
        assert!(empty.incoming.is_empty() && empty.outgoing.is_empty());
        cx.update_workspace(|workspace, window, cx| {
            for command in [
                Drive::Filter(Filter::All),
                Drive::Search("bean00999".into()),
                Drive::Synthetic(BeanGraph::synthetic(20)),
                Drive::Search("bean00012".into()),
            ] {
                drive(workspace, command, window, cx).expect("update query");
            }
        });
        cx.run_until_parked();
        let filtered = snapshot(&mut cx);
        assert_eq!(filtered.matches, 1);
        assert_eq!(filtered.selected, Some(12));
        assert_eq!(filtered.graph.nodes.len(), 20);
        let other = run(
            &mut cx,
            Drive::Follow(*filtered.outgoing.first().expect("candidate")),
        );
        assert_eq!(other.selected, Some(13));
        assert_eq!(other.matches, 20);
        cx.update_workspace(|workspace, window, cx| {
            assert!(drive(workspace, Drive::Definition, window, cx).is_err());
            drive(workspace, Drive::Search("bean".into()), window, cx).expect("start query");
            item(workspace, cx)
                .expect("open explorer")
                .update(cx, |this, cx| this.invalidate(cx));
        });
        cx.run_until_parked();
        cx.update_workspace(|workspace, _, cx| {
            let item = item(workspace, cx).expect("open explorer");
            let this = item.read(cx);
            assert!(this.graph.is_none());
            assert!(this.selected().is_none());
            assert!(this.searching.is_none());
        });
    }
}
