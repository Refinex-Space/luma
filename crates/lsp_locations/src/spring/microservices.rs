use super::{State, editor_source};
use editor::actions::{SelectSpringLanguageServer, ShowMicroservices};
use gpui::{
    ClickEvent, Entity, EventEmitter, FocusHandle, Focusable, FontWeight, KeyDownEvent, Modifiers,
    PromptButton, PromptLevel, ScrollHandle, ScrollStrategy, Task, UniformListScrollHandle,
    WeakEntity, canvas, uniform_list,
};
use project::{
    Event, Project, WorktreeId,
    spring::{
        beans::Location,
        microservices::{Evidence, Kind, Microservices, Observation, Provider, Resolution, Row},
    },
    trusted_worktrees::{TrustedWorktrees, TrustedWorktreesEvent},
};
use std::{collections::BTreeSet, ops::Range, sync::Arc, time::Duration};
use ui::{ContextMenu, ListItem, PopoverMenu, Tooltip, WithScrollbar, prelude::*};
use ui_input::{ErasedEditorEvent, InputField};
use util::ResultExt as _;
use workspace::{Item, Workspace};

pub(super) fn init(cx: &mut App) {
    cx.observe_new(|workspace: &mut Workspace, _, _| {
        workspace.register_action(|workspace, _: &ShowMicroservices, window, cx| {
            let project = workspace.project().clone();
            let (tree, source) = if let Some(item) = workspace.active_item_as::<Explorer>(cx) {
                (item.read(cx).tree, None)
            } else if let Some((tree, location)) = editor_source(workspace, cx) {
                (Some(tree), Some(location))
            } else {
                let mut trees = project.read(cx).visible_worktrees(cx);
                let tree = trees.next().map(|tree| tree.read(cx).id());
                (tree.filter(|_| trees.next().is_none()), None)
            };
            if let Some(item) = workspace.item_of_type::<Explorer>(cx) {
                item.update(cx, |this, cx| this.show(tree, source, window, cx));
                workspace.activate_item(&item, true, true, window, cx);
            } else {
                let workspace_handle = cx.weak_entity();
                let item = cx.new(|cx| {
                    let mut item = Explorer::new(workspace_handle, project, window, cx);
                    item.show(tree, source, window, cx);
                    item
                });
                workspace.add_item_to_active_pane(Box::new(item), None, true, window, cx);
            }
        });
    })
    .detach();
}

#[derive(Clone, Default)]
struct Search {
    query: String,
    module: Option<String>,
    kind: Option<Kind>,
    evidence: Option<Evidence>,
    scope: Option<Location>,
}

#[derive(Clone)]
struct Selection {
    module: String,
    kind: Kind,
    title: String,
    location: Option<Location>,
}

impl Selection {
    fn position(&self, index: &Microservices, visible: &[usize]) -> Option<usize> {
        let mut candidates = visible
            .iter()
            .enumerate()
            .filter_map(|(position, &id)| Some((position, index.rows.get(id)?)))
            .filter(|(_, row)| {
                row.kind == self.kind && row.module == self.module && row.location == self.location
            })
            .peekable();
        let (first, row) = candidates.next()?;
        // A profile can retarget a call while its Java source stays unchanged.
        // Multiple records at one location still need a matching title.
        if row.title == self.title || (self.location.is_some() && candidates.peek().is_none()) {
            return Some(first);
        }
        candidates.find_map(|(position, row)| (row.title == self.title).then_some(position))
    }
}

impl From<&Row> for Selection {
    fn from(row: &Row) -> Self {
        Self {
            module: row.module.clone(),
            kind: row.kind,
            title: row.title.clone(),
            location: row.location.clone(),
        }
    }
}

impl Search {
    fn active(&self) -> bool {
        !self.query.is_empty()
            || self.module.is_some()
            || self.kind.is_some()
            || self.evidence.is_some()
            || self.scope.is_some()
    }

    fn run(
        self,
        index: &Microservices,
        cursor: Option<Location>,
        preferred: Option<Selection>,
    ) -> (Vec<usize>, Option<usize>, Option<Location>) {
        let mut matches = index.search(self.query.trim(), self.module.as_deref(), self.kind);
        if let Some(evidence) = self.evidence {
            matches.retain(|&id| {
                index
                    .rows
                    .get(id)
                    .is_some_and(|row| row.evidence == evidence)
            });
        }
        let source = cursor.as_ref().or(self.scope.as_ref());
        let mut scope = self.scope.clone();
        let mut exact = None;
        if let Some(source) = source {
            let hits = index.at(&source.path, source.range.start);
            // Shared annotations and configuration keys can describe multiple edges. Do
            // not jump to a client just because it happened to be indexed first.
            if hits.len() > 1 || scope.is_some() {
                scope = Some(source.clone());
                let eligible = matches.into_iter().collect::<BTreeSet<_>>();
                matches = hits
                    .into_iter()
                    .filter(|id| eligible.contains(id))
                    .collect();
            } else if let Some(id) = hits.first() {
                exact = matches.iter().position(|candidate| candidate == id);
            }
        }
        let selected = exact.or_else(|| {
            let previous = preferred.and_then(|selection| selection.position(index, &matches));
            previous.or_else(|| {
                (cursor.is_none() && !matches.is_empty() && (scope.is_none() || matches.len() == 1))
                    .then_some(0)
            })
        });
        (matches, selected, scope)
    }
}

#[derive(Clone, Copy)]
enum Field {
    Query,
    Profiles,
    Port,
}

fn profiles(input: &str) -> Option<String> {
    project::spring::microservices::profiles(input)
        .ok()
        .map(|names| names.join(","))
}

fn local_port(value: &str) -> Option<u16> {
    let value = value.trim();
    if !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    value.parse().ok().filter(|&port| port != 0)
}

#[derive(PartialEq)]
struct Probe {
    row: usize,
    service: String,
    provider: Provider,
    port: u16,
}

#[derive(Default)]
enum RegistryState {
    #[default]
    Idle,
    Confirming,
    Reading,
    Failed,
    Empty,
    Expired,
    Snapshot(Observation),
}

struct Registry {
    provider: Provider,
    port: Entity<InputField>,
    state: RegistryState,
    task: Option<Task<()>>,
}

impl Registry {
    fn busy(&self) -> bool {
        matches!(
            self.state,
            RegistryState::Confirming | RegistryState::Reading
        )
    }
}

struct Explorer {
    workspace: WeakEntity<Workspace>,
    project: Entity<Project>,
    tree: Option<WorktreeId>,
    state: State,
    configuration_generation: Option<u64>,
    index: Option<Arc<Microservices>>,
    modules: Vec<String>,
    profile: String,
    profile_field: Entity<InputField>,
    search_field: Entity<InputField>,
    search: Search,
    cursor: Option<Location>,
    preferred: Option<Selection>,
    matches: Vec<usize>,
    selected_row: Option<usize>,
    link_offset: usize,
    registry: Option<Registry>,
    loading: Option<Task<()>>,
    searching: Option<Task<()>>,
    navigation: Option<Task<()>>,
    open_failed: bool,
    request: u64,
    focus: FocusHandle,
    first_link: FocusHandle,
    list_scroll: UniformListScrollHandle,
    detail_scroll: ScrollHandle,
    compact: bool,
    #[cfg(any(test, feature = "test-support"))]
    synthetic: bool,
    #[cfg(any(test, feature = "test-support"))]
    registry_requests: usize,
}

impl Explorer {
    fn new(
        workspace: WeakEntity<Workspace>,
        project: Entity<Project>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        cx.observe(&project, |this, _, cx| this.sync(cx)).detach();
        cx.subscribe_in(&project, window, |this, _, event, window, cx| match event {
            Event::WorktreeRemoved(id) if Some(*id) == this.tree => {
                this.show(None, None, window, cx);
            }
            Event::Closed | Event::RemoteIdChanged(_) => this.show(None, None, window, cx),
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
                    this.sync(cx);
                }
                _ => {}
            })
            .detach();
        }
        Self {
            workspace,
            project,
            tree: None,
            state: State::Stale,
            configuration_generation: None,
            index: None,
            modules: Vec::new(),
            profile: String::new(),
            profile_field: Self::input(Field::Profiles, window, cx),
            search_field: Self::input(Field::Query, window, cx),
            search: Search::default(),
            cursor: None,
            preferred: None,
            matches: Vec::new(),
            selected_row: None,
            link_offset: 0,
            registry: None,
            loading: None,
            searching: None,
            navigation: None,
            open_failed: false,
            request: 0,
            focus: cx.focus_handle(),
            first_link: cx.focus_handle().tab_index(0).tab_stop(true),
            list_scroll: UniformListScrollHandle::new(),
            detail_scroll: ScrollHandle::new(),
            compact: false,
            #[cfg(any(test, feature = "test-support"))]
            synthetic: false,
            #[cfg(any(test, feature = "test-support"))]
            registry_requests: 0,
        }
    }

    fn input(field: Field, window: &mut Window, cx: &mut Context<Self>) -> Entity<InputField> {
        let input = cx.new(|cx| {
            let field = match field {
                Field::Query => {
                    InputField::new(window, cx, ui::t("Search service, caller or route…"))
                        .start_icon(IconName::MagnifyingGlass)
                }
                Field::Profiles => InputField::new(window, cx, ui::t("Default or dev,local")),
                Field::Port => InputField::new(window, cx, ui::t("Local port (1–65535)")),
            };
            field.tab_index(0)
        });
        let owner = cx.weak_entity();
        let id = input.entity_id();
        input
            .read(cx)
            .editor()
            .clone()
            .subscribe(
                Box::new(move |event, _, cx| {
                    if event != ErasedEditorEvent::BufferEdited {
                        return;
                    }
                    owner
                        .update(cx, |this, cx| match field {
                            Field::Query => {
                                let query = this.search_field.read(cx).text(cx);
                                if query != this.search.query {
                                    this.search.query = query;
                                    this.refilter(cx);
                                }
                            }
                            Field::Profiles => {
                                if this.pending_profile(cx)
                                    || (this.loading.is_none() && this.index.is_none())
                                {
                                    this.reload(cx);
                                }
                            }
                            Field::Port => {
                                if let Some(registry) = &mut this.registry
                                    && registry.port.entity_id() == id
                                {
                                    registry.state = RegistryState::Idle;
                                    registry.task = None;
                                    cx.notify();
                                }
                            }
                        })
                        .log_err();
                }),
                window,
                cx,
            )
            .detach();
        input
    }

    fn show(
        &mut self,
        tree: Option<WorktreeId>,
        source: Option<Location>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if tree != self.tree {
            self.profile.clear();
            self.profile_field
                .read(cx)
                .editor()
                .clone()
                .clear(window, cx);
        }
        if tree != self.tree || source.is_some() {
            self.clear_search(window, cx);
            self.cursor = source;
            self.preferred = None;
        }
        self.tree = tree;
        self.reload(cx);
    }

    fn clear_search(&mut self, window: &mut Window, cx: &mut App) {
        self.cursor = None;
        self.search = Search::default();
        self.search_field
            .read(cx)
            .editor()
            .clone()
            .clear(window, cx);
    }

    fn pending_profile(&self, cx: &App) -> bool {
        profiles(&self.profile_field.read(cx).text(cx)).as_ref() != Some(&self.profile)
    }

    fn apply_profile(&mut self, cx: &mut Context<Self>) {
        if let Some(profile) = profiles(&self.profile_field.read(cx).text(cx)) {
            self.profile = profile;
            self.reload(cx);
        }
    }

    fn restricted(&self, cx: &App) -> bool {
        let (Some(tree), Some(trust)) = (self.tree, TrustedWorktrees::try_get_global(cx)) else {
            return false;
        };
        trust
            .read(cx)
            .restricted_worktrees(&self.project.read(cx).worktree_store(), cx)
            .iter()
            .any(|(id, _)| *id == tree)
    }

    fn state(&self, cx: &App) -> (State, Option<u64>) {
        let project = self.project.read(cx);
        if self.restricted(cx) {
            return (
                State::Message(ui::t("Trust this worktree to explore microservices")),
                None,
            );
        }
        let generation = self
            .tree
            .and_then(|tree| project.spring_project(tree))
            .map(|spring| spring.configuration_generation());
        (State::read(project, self.tree, cx), generation)
    }

    fn is_current(&self, cx: &App) -> bool {
        #[cfg(any(test, feature = "test-support"))]
        if self.synthetic {
            return !self.restricted(cx);
        }
        let (state, generation) = self.state(cx);
        self.state.matches(&state)
            && self.configuration_generation == generation
            && self
                .index
                .as_ref()
                .is_none_or(|index| self.project.read(cx).microservices_current(index, cx))
    }

    fn sync(&mut self, cx: &mut Context<Self>) {
        if self.tree.is_some() && !self.is_current(cx) {
            self.reload(cx);
        }
    }

    fn cancel_selection(&mut self) {
        self.request = self.request.wrapping_add(1);
        self.registry = None;
        self.navigation = None;
        self.open_failed = false;
        self.selected_row = None;
        self.link_offset = 0;
    }

    fn invalidate(&mut self, cx: &mut Context<Self>) {
        self.cancel_selection();
        self.loading = None;
        self.searching = None;
        self.matches.clear();
        self.modules.clear();
        self.index = None;
        self.state = State::Stale;
        self.configuration_generation = None;
        #[cfg(any(test, feature = "test-support"))]
        {
            self.synthetic = false;
        }
        cx.notify();
    }

    fn reload(&mut self, cx: &mut Context<Self>) {
        self.invalidate(cx);
        (self.state, self.configuration_generation) = self.state(cx);
        if self.restricted(cx) {
            self.cursor = None;
            self.preferred = None;
            self.search.scope = None;
            self.search.module = None;
        }
        let (Some(tree), State::Indexed(..)) = (self.tree, &self.state) else {
            return;
        };
        if self.pending_profile(cx) {
            return;
        }
        let request = self.request;
        let task = self.project.update(cx, |project, cx| {
            project.spring_microservices(tree, self.profile.clone(), cx)
        });
        self.loading = Some(cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                if this.request != request {
                    return;
                }
                this.loading = None;
                if !this.is_current(cx) {
                    this.sync(cx);
                    return;
                }
                if let Ok(index) = result
                    && index.tree == tree
                    && this.project.read(cx).microservices_current(&index, cx)
                {
                    this.set_index(index, cx);
                } else {
                    cx.notify();
                }
            })
            .log_err();
        }));
    }

    fn set_index(&mut self, index: Arc<Microservices>, cx: &mut Context<Self>) {
        self.modules = index
            .rows
            .iter()
            .map(|row| row.module.as_str())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .map(str::to_owned)
            .collect();
        if self
            .search
            .module
            .as_ref()
            .is_some_and(|module| !self.modules.contains(module))
        {
            self.search.module = None;
        }
        self.index = Some(index);
        self.refilter(cx);
    }

    fn refilter(&mut self, cx: &mut Context<Self>) {
        cx.notify();
        let Some(index) = self.index.clone() else {
            return;
        };
        self.cancel_selection();
        self.matches.clear();
        let request = self.request;
        let search = self.search.clone();
        let cursor = self.cursor.clone();
        let preferred = self.preferred.clone();
        let task = cx.background_spawn(async move { search.run(&index, cursor, preferred) });
        self.searching = Some(cx.spawn(async move |this, cx| {
            let (matches, selected, scope) = task.await;
            this.update(cx, |this, cx| {
                if this.request != request {
                    return;
                }
                this.searching = None;
                if !this.is_current(cx) {
                    this.sync(cx);
                    return;
                }
                this.cursor = None;
                this.search.scope = scope;
                this.matches = matches;
                if let Some(selected) = selected {
                    this.select(selected, cx);
                } else {
                    this.list_scroll.scroll_to_item(0, ScrollStrategy::Nearest);
                    cx.notify();
                }
            })
            .log_err();
        }));
    }

    fn selected(&self) -> Option<usize> {
        self.matches.get(self.selected_row?).copied()
    }

    fn row(&self) -> Option<&Row> {
        self.index.as_ref()?.rows.get(self.selected()?)
    }

    fn select(&mut self, row: usize, cx: &mut Context<Self>) {
        if row >= self.matches.len() {
            return;
        }
        self.cancel_selection();
        self.selected_row = Some(row);
        self.preferred = self.row().map(Selection::from);
        self.list_scroll
            .scroll_to_item(row, ScrollStrategy::Nearest);
        self.detail_scroll.set_offset(Default::default());
        cx.notify();
    }

    fn open(&mut self, target: Option<usize>, window: &mut Window, cx: &mut Context<Self>) {
        #[cfg(any(test, feature = "test-support"))]
        if self.synthetic {
            return;
        }
        if !self.is_current(cx) {
            self.sync(cx);
            return;
        }
        let (Some(index), Some(id), Some(row)) = (&self.index, self.selected(), self.row()) else {
            return;
        };
        if !match target {
            Some(position) => row.links.get(position).is_some(),
            None => row.location.is_some(),
        } {
            return;
        }
        let task = self.project.update(cx, |project, cx| {
            project.open_microservice_location(index.clone(), id, target, cx)
        });
        self.navigate(task, window, cx);
    }

    fn navigate(
        &mut self,
        task: Task<anyhow::Result<project::Location>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let request = self.request;
        self.open_failed = false;
        self.navigation = Some(cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            cx.update(|window, cx| {
                // Navigation deactivates this tab synchronously, so release its borrow first.
                let target = this
                    .update(cx, |this, cx| {
                        if this.request != request {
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

fn provider_scope(provider: Provider) -> &'static str {
    match provider {
        Provider::Nacos => "Nacos · public / DEFAULT_GROUP",
        Provider::Consul => ui::t("Consul · default datacenter"),
    }
}

impl Explorer {
    fn choose_registry(&mut self, provider: Provider, window: &mut Window, cx: &mut Context<Self>) {
        if self.row().and_then(Row::probe_service).is_none() {
            return;
        }
        let port = Self::input(Field::Port, window, cx);
        port.focus_handle(cx).focus(window, cx);
        self.registry = Some(Registry {
            provider,
            port,
            state: RegistryState::Idle,
            task: None,
        });
        cx.notify();
    }

    fn probe(&self, cx: &App) -> Option<Probe> {
        let registry = self.registry.as_ref()?;
        Some(Probe {
            row: self.selected()?,
            service: self.row()?.probe_service()?.to_owned(),
            provider: registry.provider,
            port: local_port(&registry.port.read(cx).text(cx))?,
        })
    }

    fn confirm(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.is_current(cx) {
            self.sync(cx);
            return;
        }
        let (Some(probe), Some(index)) = (self.probe(cx), self.index.clone()) else {
            return;
        };
        let Some(registry) = self.registry.as_mut().filter(|registry| !registry.busy()) else {
            return;
        };
        let request = self.request;
        let answer = window.prompt(
            PromptLevel::Info,
            ui::t("Read this local registry once?"),
            Some(&format!(
                "{}\n{} · {}\nGET http://127.0.0.1:{}",
                provider_scope(probe.provider),
                ui::t("Service name"),
                probe.service,
                probe.port
            )),
            &[
                PromptButton::new(ui::t("Read once")),
                PromptButton::cancel(ui::t("Cancel")),
            ],
            cx,
        );
        registry.state = RegistryState::Confirming;
        registry.task = Some(cx.spawn(async move |this, cx| {
            let confirmed = answer.await == Ok(0);
            let task = this
                .update(cx, |this, cx| {
                    if this.request != request || this.probe(cx).as_ref() != Some(&probe) {
                        return None;
                    }
                    if !this.is_current(cx) {
                        this.sync(cx);
                        return None;
                    }
                    let registry = this.registry.as_mut()?;
                    if !matches!(registry.state, RegistryState::Confirming) {
                        return None;
                    }
                    cx.notify();
                    registry.state = RegistryState::Idle;
                    if !confirmed {
                        return None;
                    }
                    #[cfg(any(test, feature = "test-support"))]
                    {
                        if this.synthetic {
                            return None;
                        }
                        this.registry_requests += 1;
                    }
                    registry.state = RegistryState::Reading;
                    Some(this.project.update(cx, |project, cx| {
                        project.observe_microservice(
                            index,
                            probe.row,
                            probe.provider,
                            probe.port,
                            cx,
                        )
                    }))
                })
                .log_err()
                .flatten();
            let Some(task) = task else {
                return;
            };
            let result = task.await;
            this.update(cx, |this, cx| this.received(request, &probe, result, cx))
                .log_err();
        }));
        cx.notify();
    }

    fn received(
        &mut self,
        request: u64,
        probe: &Probe,
        result: anyhow::Result<Observation>,
        cx: &mut Context<Self>,
    ) {
        if self.request != request || self.probe(cx).as_ref() != Some(probe) {
            return;
        }
        if !self.is_current(cx) {
            self.sync(cx);
            return;
        }
        let Some(registry) = self.registry.as_mut() else {
            return;
        };
        if !matches!(registry.state, RegistryState::Reading) {
            return;
        }
        cx.notify();
        registry.task = None;
        registry.state = match result {
            Ok(snapshot)
                if snapshot.service == probe.service
                    && snapshot.provider == probe.provider
                    && snapshot.port == probe.port =>
            {
                if snapshot.expired() {
                    RegistryState::Expired
                } else if snapshot.instances == 0 {
                    RegistryState::Empty
                } else {
                    RegistryState::Snapshot(snapshot)
                }
            }
            _ => RegistryState::Failed,
        };
        if matches!(
            registry.state,
            RegistryState::Snapshot(_) | RegistryState::Empty
        ) {
            let expiry = cx.background_executor().timer(Duration::from_secs(60));
            registry.task = Some(cx.spawn(async move |this, cx| {
                expiry.await;
                this.update(cx, |this, cx| {
                    if this.request == request
                        && let Some(registry) = &mut this.registry
                    {
                        registry.state = RegistryState::Expired;
                        registry.task = None;
                        cx.notify();
                    }
                })
                .log_err();
            }));
        }
    }
}

fn kind_label(kind: Kind) -> &'static str {
    match kind {
        Kind::Service => ui::t("Services"),
        Kind::Client => ui::t("Feign clients"),
        Kind::Mapping => ui::t("Feign mappings"),
        Kind::Call => ui::t("Call sites"),
        Kind::Route => ui::t("Gateway routes"),
        Kind::Discovery => ui::t("Service discovery"),
        Kind::Configuration => ui::t("Configuration sources"),
        Kind::LoadBalanced => "@LoadBalanced",
        Kind::RefreshScope => "@RefreshScope",
        Kind::Build => ui::t("Build dependencies"),
        Kind::Launch => ui::t("Launch configurations"),
    }
}

fn kind_icon(kind: Kind) -> IconName {
    match kind {
        Kind::Service => IconName::Server,
        Kind::Client | Kind::Call => IconName::ArrowUpRight,
        Kind::Mapping | Kind::Route => IconName::GitBranch,
        Kind::Discovery => IconName::MagnifyingGlass,
        Kind::Configuration | Kind::RefreshScope => IconName::FileTextOutlined,
        Kind::LoadBalanced => IconName::ArrowRightLeft,
        Kind::Build => IconName::Box,
        Kind::Launch => IconName::PlayOutlined,
    }
}

fn evidence_label(evidence: Evidence) -> &'static str {
    match evidence {
        Evidence::Source => ui::t("Source code"),
        Evidence::Configuration => ui::t("Configuration files"),
        Evidence::Classpath => ui::t("Build classpath"),
        Evidence::Dashboard => ui::t("Spring Boot Dashboard"),
    }
}

fn resolution_label(resolution: Resolution) -> (&'static str, Color) {
    match resolution {
        Resolution::Declared => (ui::t("Declared"), Color::Muted),
        Resolution::Candidate => (ui::t("Static candidate"), Color::Accent),
        Resolution::Ambiguous => (ui::t("Conflicting candidates"), Color::Warning),
        Resolution::Unresolved => (ui::t("Unresolved target"), Color::Warning),
        Resolution::External => (ui::t("External target"), Color::Muted),
        Resolution::Disabled => (ui::t("Disabled"), Color::Muted),
    }
}

fn caption(text: impl Into<SharedString>) -> Label {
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

fn heading(label: &'static str, cx: &App) -> Div {
    h_flex()
        .w_full()
        .min_w_0()
        .min_h(rems(1.85))
        .gap_2()
        .flex_wrap()
        .border_b_1()
        .border_color(cx.theme().colors().border_variant)
        .child(
            Label::new(label)
                .weight(FontWeight::MEDIUM)
                .size(LabelSize::Small),
        )
}

fn fact(name: &'static str, value: &str, cx: &App) -> Div {
    h_flex()
        .w_full()
        .min_w_0()
        .gap_2()
        .child(div().w(rems(8.)).flex_none().child(caption(name)))
        .child(
            div()
                .id(name)
                .min_w_0()
                .flex_1()
                .tooltip(Tooltip::text(value.to_owned()))
                .child(
                    Label::new(value.to_owned())
                        .buffer_font(cx)
                        .size(LabelSize::Small)
                        .truncate(),
                ),
        )
}

impl Explorer {
    fn current_click(
        &self,
        cx: &Context<Self>,
        on_click: impl Fn(&mut Self, &ClickEvent, &mut Window, &mut Context<Self>) + 'static,
    ) -> impl Fn(&ClickEvent, &mut Window, &mut App) + 'static {
        let request = self.request;
        cx.listener(move |this, event, window, cx| {
            if this.request == request && this.is_current(cx) {
                on_click(this, event, window, cx);
            } else {
                this.sync(cx);
            }
        })
    }

    fn menu<T: Clone + PartialEq + 'static>(
        &self,
        id: &'static str,
        icon: IconName,
        current: Option<T>,
        options: Vec<(Option<T>, String)>,
        change: fn(&mut Self, Option<T>, &mut Window, &mut Context<Self>),
        cx: &Context<Self>,
    ) -> Div {
        let label = options
            .iter()
            .find(|(value, _)| *value == current)
            .or_else(|| options.iter().find(|(value, _)| value.is_none()))
            .map(|(_, label)| label.clone())
            .unwrap_or_else(|| ui::t("Choose worktree").to_owned());
        let owner = cx.weak_entity();
        let request = self.request;
        let menu = PopoverMenu::new(id)
            .trigger_with_tooltip(
                Button::new((id, 0usize), label.clone())
                    .start_icon(Icon::new(icon).size(IconSize::Small).color(Color::Muted))
                    .end_icon(Icon::new(IconName::ChevronDown).size(IconSize::XSmall))
                    .label_size(LabelSize::Small)
                    .tab_index(0_isize)
                    .truncate(true)
                    .disabled(options.is_empty()),
                Tooltip::text(label),
            )
            .menu(move |window, cx| {
                Some(ContextMenu::build(window, cx, |mut menu, _, _| {
                    for (value, label) in &options {
                        let owner = owner.clone();
                        let value = value.clone();
                        menu = menu.toggleable_entry(
                            label.clone(),
                            value == current,
                            IconPosition::End,
                            None,
                            move |window, cx| {
                                owner
                                    .update(cx, |this, cx| {
                                        if request == this.request && this.is_current(cx) {
                                            change(this, value.clone(), window, cx);
                                        } else {
                                            this.sync(cx);
                                        }
                                    })
                                    .log_err();
                            },
                        );
                    }
                    menu
                }))
            });
        div()
            .min_w_0()
            .max_w(rems(14.))
            .overflow_hidden()
            .child(menu)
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
            || self
                .index
                .as_ref()
                .is_some_and(|index| index.limited || index.omitted > 0);
        let dashboard = cx.build_action("spring::ShowBootDashboard", None).ok();
        let draft = profiles(&self.profile_field.read(cx).text(cx));
        v_flex()
            .w_full()
            .flex_none()
            .min_w_0()
            .border_b_1()
            .border_color(cx.theme().colors().border)
            .child(
                h_flex()
                    .w_full()
                    .min_w_0()
                    .gap_2()
                    .flex_wrap()
                    .px_2()
                    .py_1()
                    .child(self.menu(
                        "microservice-tree",
                        IconName::Folder,
                        self.tree,
                        trees,
                        |this, tree, window, cx| this.show(tree, None, window, cx),
                        cx,
                    ))
                    .when_some(dashboard, |row, action| {
                        row.child(
                            Button::new("microservice-dashboard", ui::t("Spring Boot Dashboard"))
                                .start_icon(
                                    Icon::new(IconName::Blocks)
                                        .size(IconSize::Small)
                                        .color(Color::Muted),
                                )
                                .label_size(LabelSize::Small)
                                .tab_index(0_isize)
                                .on_click(move |_, window, cx| {
                                    window.dispatch_action(action.boxed_clone(), cx)
                                }),
                        )
                    })
                    .child(div().flex_1())
                    .when(
                        matches!(self.state, State::Indexed(..)) || self.index.is_some(),
                        |row| {
                            row.child(
                                h_flex()
                                    .gap_1()
                                    .min_w_0()
                                    .child(caption(ui::t("Static profiles")))
                                    .child(div().w(px(196.)).child(self.profile_field.clone()))
                                    .child(
                                        icon_button(
                                            "microservice-apply",
                                            IconName::Check,
                                            ui::t("Apply profiles"),
                                        )
                                        .disabled(draft.is_none() || !self.pending_profile(cx))
                                        .on_click(
                                            cx.listener(|this, _, _, cx| this.apply_profile(cx)),
                                        ),
                                    ),
                            )
                        },
                    )
                    .child(
                        icon_button("microservice-refresh", IconName::RotateCw, ui::t("Refresh"))
                            .on_click(cx.listener(|this, _, _, cx| this.reload(cx))),
                    ),
            )
            .when(
                partial
                    || self.navigation.is_some()
                    || self.open_failed
                    || self.search.scope.is_some(),
                |panel| {
                    panel.child(
                        h_flex()
                            .w_full()
                            .gap_2()
                            .flex_wrap()
                            .px_3()
                            .pb_1()
                            .when(partial, |row| {
                                row.child(
                                    caption(ui::t("Partial Spring index")).color(Color::Warning),
                                )
                            })
                            .when(self.open_failed, |row| {
                                row.child(
                                    caption(ui::t("Could not open Spring source"))
                                        .color(Color::Error),
                                )
                            })
                            .when(self.navigation.is_some(), |row| {
                                row.child(caption(ui::t("Opening Spring source…")))
                            })
                            .when(self.search.scope.is_some(), |row| {
                                row.child(
                                    Button::new("microservice-cursor", ui::t("At cursor"))
                                        .start_icon(
                                            Icon::new(IconName::Crosshair).size(IconSize::Small),
                                        )
                                        .end_icon(Icon::new(IconName::Close).size(IconSize::XSmall))
                                        .aria_label(ui::t("Remove cursor filter"))
                                        .tooltip(Tooltip::text(ui::t("Remove cursor filter")))
                                        .label_size(LabelSize::Small)
                                        .tab_index(0_isize)
                                        .toggle_state(true)
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.search.scope = None;
                                            this.refilter(cx);
                                        })),
                                )
                            }),
                    )
                },
            )
    }

    fn filters(&self, cx: &Context<Self>) -> Div {
        let modules = std::iter::once((None, ui::t("All modules").to_owned()))
            .chain(
                self.modules
                    .iter()
                    .map(|module| (Some(module.clone()), module.clone())),
            )
            .collect();
        let kinds = [
            Kind::Service,
            Kind::Client,
            Kind::Mapping,
            Kind::Call,
            Kind::Route,
            Kind::Discovery,
            Kind::Configuration,
            Kind::LoadBalanced,
            Kind::RefreshScope,
            Kind::Build,
            Kind::Launch,
        ];
        let kinds = std::iter::once((None, ui::t("All kinds").to_owned()))
            .chain(
                kinds
                    .into_iter()
                    .map(|kind| (Some(kind), kind_label(kind).to_owned())),
            )
            .collect();
        let evidence = [
            Evidence::Source,
            Evidence::Configuration,
            Evidence::Classpath,
            Evidence::Dashboard,
        ];
        let evidence = std::iter::once((None, ui::t("All sources").to_owned()))
            .chain(
                evidence
                    .into_iter()
                    .map(|value| (Some(value), evidence_label(value).to_owned())),
            )
            .collect();
        let total = self.index.as_ref().map_or(0, |index| index.rows.len());
        h_flex()
            .w_full()
            .min_w_0()
            .flex_wrap()
            .gap_1()
            .child(self.menu(
                "microservice-module",
                IconName::Box,
                self.search.module.clone(),
                modules,
                |this, module, _, cx| {
                    this.search.module = module;
                    this.refilter(cx);
                },
                cx,
            ))
            .child(self.menu(
                "microservice-kind",
                IconName::Filter,
                self.search.kind,
                kinds,
                |this, kind, _, cx| {
                    this.search.kind = kind;
                    this.refilter(cx);
                },
                cx,
            ))
            .child(self.menu(
                "microservice-evidence",
                IconName::FileCode,
                self.search.evidence,
                evidence,
                |this, evidence, _, cx| {
                    this.search.evidence = evidence;
                    this.refilter(cx);
                },
                cx,
            ))
            .child(div().flex_1())
            .when(self.search.active(), |row| {
                row.child(
                    icon_button(
                        "microservice-clear",
                        IconName::Close,
                        ui::t("Clear filters"),
                    )
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.clear_search(window, cx);
                        this.refilter(cx);
                    })),
                )
            })
            .child(caption(format!("{} / {total}", self.matches.len())))
    }

    fn list_item(&self, position: usize, window: &Window, cx: &Context<Self>) -> Option<ListItem> {
        let id = *self.matches.get(position)?;
        let row = self.index.as_ref()?.rows.get(id)?;
        let selected = self.selected_row == Some(position);
        let (resolution, _) = resolution_label(row.resolution);
        let warning = matches!(
            row.resolution,
            Resolution::Ambiguous | Resolution::Unresolved
        );
        let summary = format!("{} · {}", row.module, kind_label(row.kind));
        let description = format!(
            "{}\n{summary}\n{} · {resolution}",
            row.title,
            evidence_label(row.evidence)
        );
        Some(
            ListItem::new(("microservice", id))
                .inset(true)
                .rounded()
                .height(rems(3.1))
                .aria_role(gpui::Role::Button)
                .aria_label(description.clone())
                .aria_keyshortcuts("Enter Shift+Enter")
                .tooltip(Tooltip::text(description))
                .toggle_state(selected)
                .when(selected && self.focus.is_focused(window), |item| {
                    item.aria_active_descendant()
                })
                .start_slot(Icon::new(kind_icon(row.kind)).size(IconSize::Small).color(
                    if selected {
                        Color::Accent
                    } else {
                        Color::Muted
                    },
                ))
                .child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .overflow_hidden()
                        .child(Label::new(row.title.clone()).buffer_font(cx).truncate())
                        .child(caption(summary)),
                )
                .when(warning, |item| {
                    item.end_slot(
                        Icon::new(if row.resolution == Resolution::Ambiguous {
                            IconName::Warning
                        } else {
                            IconName::CircleHelp
                        })
                        .size(IconSize::Small)
                        .color(Color::Warning),
                    )
                })
                .on_click(self.current_click(cx, move |this, event, window, cx| {
                    this.focus.focus(window, cx);
                    if !selected {
                        this.select(position, cx);
                    }
                    if event.click_count() == 2 {
                        this.open(None, window, cx);
                    }
                })),
        )
    }

    fn sidebar(&self, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let list = uniform_list(
            "microservices-list",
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
                    .h(gpui::relative(0.4))
                    .min_h(rems(12.))
                    .max_h(rems(19.))
                    .border_b_1()
            })
            .when(!self.compact, |panel| {
                panel.h_full().w(rems(27.)).border_r_1()
            })
            .border_color(cx.theme().colors().border)
            .bg(cx.theme().colors().panel_background)
            .child(
                v_flex()
                    .p_2()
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

impl Explorer {
    fn source_button(
        &self,
        target: Option<usize>,
        title: &str,
        location: &Location,
        cx: &Context<Self>,
    ) -> Button {
        let line = location.range.start.line.saturating_add(1);
        let name = location
            .path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy();
        let path = self
            .tree
            .and_then(|tree| self.project.read(cx).worktree_for_id(tree, cx))
            .and_then(|tree| location.path.strip_prefix(tree.read(cx).abs_path()).ok())
            .map(|path| path.to_string_lossy())
            .unwrap_or_else(|| name.clone());
        let tooltip = format!("{title}\n{path}:{line}");
        Button::new(
            ("microservice-source", target.map_or(0, |id| id + 1)),
            format!("{name}:{line}"),
        )
        .start_icon(
            Icon::new(IconName::FileCode)
                .size(IconSize::Small)
                .color(Color::Muted),
        )
        .label_size(LabelSize::Small)
        .color(Color::Accent)
        .tab_index(0_isize)
        .truncate(true)
        .aria_label(tooltip.clone())
        .tooltip(Tooltip::text(tooltip))
        .when(target == Some(self.link_offset), |button| {
            button.track_focus(&self.first_link)
        })
        .on_click(self.current_click(cx, move |this, _, window, cx| this.open(target, window, cx)))
    }

    fn summary(&self, row: &Row, cx: &Context<Self>) -> Div {
        let (label, color) = resolution_label(row.resolution);
        let edge = row.resolution != Resolution::External
            && matches!(
                row.kind,
                Kind::Client | Kind::Mapping | Kind::Route | Kind::Call
            );
        v_flex()
            .min_w_0()
            .w_full()
            .gap_1()
            .child(
                heading(ui::t("Static analysis"), cx)
                    .child(caption(evidence_label(row.evidence)))
                    .child(div().flex_1())
                    .child(caption(label).color(color)),
            )
            .child(
                h_flex()
                    .w_full()
                    .min_w_0()
                    .gap_2()
                    .pt_1()
                    .child(
                        Icon::new(kind_icon(row.kind))
                            .size(IconSize::Small)
                            .color(Color::Accent),
                    )
                    .child(
                        div()
                            .id("microservice-title")
                            .min_w_0()
                            .flex_1()
                            .tooltip(Tooltip::text(row.title.clone()))
                            .child(
                                Label::new(row.title.clone())
                                    .weight(FontWeight::MEDIUM)
                                    .buffer_font(cx)
                                    .truncate(),
                            ),
                    ),
            )
            .when(!row.detail.is_empty(), |section| {
                section.child(
                    div()
                        .id("microservice-detail-text")
                        .w_full()
                        .min_w_0()
                        .tooltip(Tooltip::text(row.detail.clone()))
                        .child(
                            Label::new(row.detail.clone())
                                .size(LabelSize::Small)
                                .color(Color::Muted)
                                .line_clamp(3),
                        ),
                )
            })
            .child(div().h_1())
            .child(fact(ui::t("Module"), &row.module, cx))
            .child(fact(ui::t("Kind"), kind_label(row.kind), cx))
            .when_some(row.service.as_deref(), |section, service| {
                section.child(fact(
                    if edge {
                        ui::t("Target service")
                    } else {
                        ui::t("Service name")
                    },
                    service,
                    cx,
                ))
            })
            .when_some(row.location.as_ref(), |section, location| {
                section.child(
                    h_flex()
                        .w_full()
                        .min_w_0()
                        .flex_wrap()
                        .gap_2()
                        .child(
                            div()
                                .w(rems(8.))
                                .flex_none()
                                .child(caption(ui::t("Source"))),
                        )
                        .child(
                            div()
                                .min_w_0()
                                .overflow_hidden()
                                .child(self.source_button(None, &row.title, location, cx)),
                        ),
                )
            })
    }

    fn links(&self, row: &Row, cx: &Context<Self>) -> Div {
        const PAGE: usize = 6;
        let total = row.links.len();
        let offset = self.link_offset;
        let end = (offset + PAGE).min(total);
        let title = if row.resolution == Resolution::Ambiguous {
            ui::t("Choose a candidate source")
        } else {
            ui::t("Related sources")
        };
        let header = heading(title, cx)
            .child(div().flex_1())
            .when(total > PAGE, |header| {
                header
                    .child(caption(format!("{}–{end} / {total}", offset + 1)))
                    .child(
                        icon_button(
                            "microservice-previous",
                            IconName::ChevronLeft,
                            ui::t("Previous page"),
                        )
                        .disabled(offset == 0)
                        .on_click(self.current_click(
                            cx,
                            move |this, _, _, cx| {
                                this.link_offset = offset.saturating_sub(PAGE);
                                cx.notify();
                            },
                        )),
                    )
                    .child(
                        icon_button(
                            "microservice-next",
                            IconName::ChevronRight,
                            ui::t("Next page"),
                        )
                        .disabled(end >= total)
                        .on_click(self.current_click(
                            cx,
                            move |this, _, _, cx| {
                                if end < total {
                                    this.link_offset = end;
                                    cx.notify();
                                }
                            },
                        )),
                    )
            });
        v_flex().min_w_0().w_full().gap_1().child(header).children(
            row.links
                .iter()
                .enumerate()
                .skip(offset)
                .take(PAGE)
                .map(|(id, link)| {
                    let title = format!("{} · {}", link.module, link.title);
                    h_flex()
                        .min_w_0()
                        .w_full()
                        .gap_2()
                        .flex_wrap()
                        .child(
                            Icon::new(IconName::ArrowRight)
                                .size(IconSize::Small)
                                .color(Color::Muted),
                        )
                        .child(
                            div()
                                .id(("microservice-link", id))
                                .min_w(rems(7.))
                                .flex_1()
                                .overflow_hidden()
                                .tooltip(Tooltip::text(title.clone()))
                                .child(Label::new(title.clone()).size(LabelSize::Small).truncate()),
                        )
                        .child(div().min_w_0().overflow_hidden().child(self.source_button(
                            Some(id),
                            &title,
                            &link.location,
                            cx,
                        )))
                }),
        )
    }

    fn registry_status(&self, registry: &Registry, cx: &App) -> Label {
        let expired = ui::t("Registry snapshot expired");
        let (status, color) = match &registry.state {
            RegistryState::Idle => {
                let text = registry.port.read(cx).text(cx);
                if !text.trim().is_empty() && local_port(&text).is_none() {
                    (ui::t("Enter a local port from 1 to 65535."), Color::Warning)
                } else {
                    (provider_scope(registry.provider), Color::Muted)
                }
            }
            RegistryState::Confirming => (ui::t("Awaiting confirmation…"), Color::Muted),
            RegistryState::Reading => (ui::t("Reading local registry…"), Color::Accent),
            RegistryState::Failed => (ui::t("Could not read the local registry."), Color::Error),
            RegistryState::Empty => (
                ui::t("No instances visible in this registry. Service status unknown."),
                Color::Warning,
            ),
            RegistryState::Expired => (expired, Color::Muted),
            RegistryState::Snapshot(snapshot) if snapshot.expired() => (expired, Color::Muted),
            RegistryState::Snapshot(snapshot) => {
                let counts = format!(
                    "{} {}  ·  {} {}  ·  {}",
                    ui::t("Visible instances"),
                    snapshot.instances,
                    ui::t("Healthy instances"),
                    snapshot.healthy,
                    ui::t("Valid for 60 seconds")
                );
                return Label::new(counts)
                    .size(LabelSize::Small)
                    .color(if snapshot.healthy == 0 {
                        Color::Warning
                    } else {
                        Color::Default
                    });
            }
        };
        Label::new(status).size(LabelSize::Small).color(color)
    }

    fn registration(&self, service: &str, cx: &Context<Self>) -> Div {
        let choose = |provider, label| {
            let selected = self
                .registry
                .as_ref()
                .is_some_and(|registry| registry.provider == provider);
            Button::new(label, label)
                .label_size(LabelSize::Small)
                .tab_index(0_isize)
                .toggle_state(selected)
                .tooltip(Tooltip::text(provider_scope(provider)))
                .on_click(self.current_click(cx, move |this, _, window, cx| {
                    if selected {
                        this.registry = None;
                        cx.notify();
                    } else {
                        this.choose_registry(provider, window, cx);
                    }
                }))
        };
        v_flex()
            .min_w_0()
            .w_full()
            .gap_2()
            .child(
                heading(ui::t("Local registry snapshot"), cx)
                    .when(self.registry.is_none(), |header| {
                        header.child(caption(ui::t("Not queried")))
                    }),
            )
            .child(fact(ui::t("Service name"), service, cx))
            .child(
                h_flex()
                    .gap_2()
                    .w_full()
                    .min_w_0()
                    .flex_wrap()
                    .child(
                        div()
                            .w(rems(8.))
                            .flex_none()
                            .child(caption(ui::t("Registry"))),
                    )
                    .child(choose(Provider::Consul, "Consul"))
                    .child(choose(Provider::Nacos, "Nacos")),
            )
            .when_some(self.registry.as_ref(), |panel, registry| {
                panel
                    .child(
                        h_flex()
                            .w_full()
                            .min_w_0()
                            .gap_2()
                            .flex_wrap()
                            .child(div().w(rems(8.)).flex_none().child(caption("127.0.0.1")))
                            .child(div().w(px(196.)).child(registry.port.clone()))
                            .child(
                                Button::new("microservice-probe", ui::t("Read once"))
                                    .style(ButtonStyle::Outlined)
                                    .disabled(registry.busy() || self.probe(cx).is_none())
                                    .label_size(LabelSize::Small)
                                    .tab_index(0_isize)
                                    .on_click(self.current_click(cx, |this, _, window, cx| {
                                        this.confirm(window, cx)
                                    })),
                            ),
                    )
                    .child(self.registry_status(registry, cx))
            })
    }

    fn key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let key = event.keystroke.key.as_str();
        let related = key == "enter" && event.keystroke.modifiers == Modifiers::shift();
        if event.keystroke.modifiers.modified() && !related {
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
        } else if key == "enter"
            && !related
            && self
                .profile_field
                .focus_handle(cx)
                .contains_focused(window, cx)
        {
            self.apply_profile(cx);
        } else if searching || self.focus.is_focused(window) {
            match key {
                "/" if !searching => self.search_field.focus_handle(cx).focus(window, cx),
                "up" | "down" | "home" | "end" if !self.matches.is_empty() => {
                    let last = self.matches.len() - 1;
                    let position = match key {
                        "up" => self.selected_row.unwrap_or_default().saturating_sub(1),
                        "down" => self
                            .selected_row
                            .map_or(0, |position| (position + 1).min(last)),
                        "home" if !searching => 0,
                        "end" if !searching => last,
                        _ => return,
                    };
                    if self.selected_row != Some(position) {
                        self.select(position, cx);
                    }
                }
                "enter" if related => {
                    if let Some(row) = self.row() {
                        if row.links.len() == 1 && row.resolution != Resolution::Ambiguous {
                            self.open(Some(0), window, cx);
                        } else if !row.links.is_empty() {
                            self.first_link.focus(window, cx);
                            self.detail_scroll.scroll_to_top_of_item(1);
                        }
                    }
                }
                "enter" => self.open(None, window, cx),
                _ => return,
            }
        } else {
            return;
        }
        cx.stop_propagation();
        cx.notify();
    }

    fn message(&self, cx: &App) -> &'static str {
        if self.tree.is_none() {
            return ui::t("Choose a worktree to explore microservices");
        }
        if self.index.is_some() {
            return if self.searching.is_some() {
                ui::t("Searching…")
            } else if self
                .index
                .as_ref()
                .is_some_and(|index| index.rows.is_empty())
            {
                ui::t("No microservices found in this worktree")
            } else if self.matches.is_empty() {
                ui::t("No matches")
            } else if self.search.scope.is_some() {
                ui::t("Choose a result at the cursor")
            } else {
                ui::t("No microservice at the cursor")
            };
        }
        match &self.state {
            State::Message(message) => message,
            State::Stale => ui::t("Spring results are out of date"),
            State::Configure => {
                ui::t("Select a trusted Spring Tools JAR to explore microservices.")
            }
            State::Failed => ui::t("Spring Tools failed"),
            State::Indexed(..) if profiles(&self.profile_field.read(cx).text(cx)).is_none() => {
                ui::t("Use comma-separated Spring profile names.")
            }
            State::Indexed(..) if self.pending_profile(cx) => {
                ui::t("Apply profiles to update the static analysis.")
            }
            State::Indexed(..) if self.loading.is_some() => ui::t("Indexing microservices…"),
            State::Indexed(..) => ui::t("Could not index microservices"),
        }
    }

    fn empty(&self, cx: &Context<Self>) -> Div {
        let failed = matches!(self.state, State::Failed);
        let retry = self.index.is_none()
            && self.loading.is_none()
            && matches!(self.state, State::Indexed(..))
            && !self.pending_profile(cx);
        v_flex()
            .flex_1()
            .min_w_0()
            .min_h_0()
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
                Label::new(self.message(cx))
                    .color(Color::Muted)
                    .text_center()
                    .line_clamp(3),
            )
            .when(failed || matches!(self.state, State::Configure), |column| {
                column.child(
                    Button::new("microservice-configure", ui::t("Select Spring Tools JAR"))
                        .style(ButtonStyle::Outlined)
                        .tab_index(0_isize)
                        .on_click(|_, window, cx| {
                            window.dispatch_action(Box::new(SelectSpringLanguageServer), cx)
                        }),
                )
            })
            .when(failed || retry, |column| {
                column.child(
                    Button::new("microservice-retry", ui::t("Retry"))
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
                self.index.is_some()
                    && self.matches.is_empty()
                    && self.search.active()
                    && self.searching.is_none(),
                |column| {
                    column.child(
                        Button::new("microservice-clear-empty", ui::t("Clear filters"))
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

impl Render for Explorer {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let compact = self.compact;
        let owner = cx.entity();
        let detail = if let Some(row) = self.row() {
            v_flex()
                .id("microservice-detail")
                .min_w_0()
                .min_h_0()
                .flex_1()
                .p_3()
                .gap_3()
                .overflow_y_scroll()
                .track_scroll(&self.detail_scroll)
                .child(self.summary(row, cx).flex_none())
                .when(!row.links.is_empty(), |panel| {
                    panel.child(self.links(row, cx).flex_none())
                })
                .when_some(row.probe_service(), |panel, service| {
                    panel.child(self.registration(service, cx).flex_none())
                })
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
            .key_context("MicroservicesExplorer")
            .capture_key_down(cx.listener(Self::key_down))
            .child(
                canvas(
                    move |bounds, window, cx| {
                        let narrow = bounds.size.width < rems(59.).to_pixels(window.rem_size());
                        if compact != narrow {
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
                    .min_w_0()
                    .min_h_0()
                    .when(compact, |body| body.flex_col())
                    .child(self.sidebar(window, cx))
                    .child(detail),
            )
    }
}

impl Focusable for Explorer {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl EventEmitter<()> for Explorer {}

impl Item for Explorer {
    type Event = ();

    fn deactivated(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.registry = None;
        self.navigation = None;
        cx.notify();
    }

    fn tab_content_text(&self, _: usize, _: &App) -> SharedString {
        ui::t("Microservices Explorer").into()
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
    Synthetic(Arc<Microservices>),
    Select(usize),
    Search(String),
    Module(Option<String>),
    Kind(Option<Kind>),
    Evidence(Option<Evidence>),
    Profile(String),
    Open,
    Target(usize),
    Refresh,
    Clear,
    Prepare(Provider, String),
}

#[cfg(any(test, feature = "test-support"))]
pub struct Snapshot {
    pub index: Arc<Microservices>,
    pub selected: Option<usize>,
    pub matches: usize,
    pub visible: Vec<usize>,
    pub registry_requests: usize,
}

#[cfg(any(test, feature = "test-support"))]
fn item(workspace: &Workspace, cx: &App) -> anyhow::Result<Entity<Explorer>> {
    use anyhow::Context as _;
    workspace
        .item_of_type::<Explorer>(cx)
        .context("Microservices Explorer is not open")
}

#[cfg(any(test, feature = "test-support"))]
pub fn ready(workspace: &Workspace, cx: &App) -> anyhow::Result<Option<Snapshot>> {
    let item = item(workspace, cx)?;
    let this = item.read(cx);
    anyhow::ensure!(!this.open_failed, "Could not open microservice source");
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
            this.message(cx)
        );
        return Ok(None);
    };
    Ok(Some(Snapshot {
        index,
        selected: this.selected(),
        matches: this.matches.len(),
        visible: this.matches.clone(),
        registry_requests: this.registry_requests,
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
                this.clear_search(window, cx);
                this.preferred = None;
                this.profile.clone_from(&index.profile);
                this.profile_field
                    .read(cx)
                    .editor()
                    .clone()
                    .set_text(&this.profile, window, cx);
                this.tree = Some(index.tree);
                this.synthetic = true;
                this.set_index(index, cx);
            }
            Drive::Select(id) => {
                ensure!(this.is_current(cx), "Microservices index has changed");
                let position = this
                    .matches
                    .iter()
                    .position(|candidate| *candidate == id)
                    .context("No such filtered microservice")?;
                this.select(position, cx);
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
            Drive::Module(module) => {
                this.search.module = module;
                this.refilter(cx);
            }
            Drive::Kind(kind) => {
                this.search.kind = kind;
                this.refilter(cx);
            }
            Drive::Evidence(evidence) => {
                this.search.evidence = evidence;
                this.refilter(cx);
            }
            Drive::Profile(profile) => {
                ensure!(profiles(&profile).is_some(), "Invalid static profiles");
                this.profile_field
                    .read(cx)
                    .editor()
                    .clone()
                    .set_text(&profile, window, cx);
                this.apply_profile(cx);
            }
            Drive::Refresh => this.reload(cx),
            Drive::Clear => {
                this.clear_search(window, cx);
                this.refilter(cx);
            }
            Drive::Prepare(provider, port) => {
                ensure!(this.is_current(cx), "Microservices index has changed");
                ensure!(
                    this.row().and_then(Row::probe_service).is_some(),
                    "No queryable service selected"
                );
                this.choose_registry(provider, window, cx);
                let registry = this.registry.as_ref().context("No registry form")?;
                registry
                    .port
                    .read(cx)
                    .editor()
                    .clone()
                    .set_text(&port, window, cx);
                if this.compact {
                    this.detail_scroll.scroll_to_bottom();
                }
            }
            command @ (Drive::Open | Drive::Target(_)) => {
                ensure!(!this.synthetic && this.is_current(cx), "Source unavailable");
                let row = this.row().context("No selected microservice")?;
                let target = if let Drive::Target(id) = command {
                    ensure!(id < row.links.len(), "Missing related source");
                    Some(id)
                } else {
                    ensure!(row.location.is_some(), "Missing source");
                    None
                };
                this.open(target, window, cx);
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
    use project::spring::microservices::Link;
    use project::trusted_worktrees::{self, PathTrust};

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
        let mut context = EditorLspTestContext::new(language, Default::default(), cx).await;
        context.update_workspace(|workspace, _, cx| {
            trusted_worktrees::init(Default::default(), cx);
            let project = workspace.project().read(cx);
            let store = project.worktree_store();
            let tree = project
                .worktrees(cx)
                .next()
                .expect("fixture worktree")
                .read(cx)
                .id();
            TrustedWorktrees::try_get_global(cx)
                .expect("trust store")
                .update(cx, |trust, cx| {
                    trust.trust(
                        &store,
                        [PathTrust::Worktree(tree)].into_iter().collect(),
                        cx,
                    );
                });
        });
        context.set_state("/*😀*/ class «StockClientˇ» {}");
        context.run_until_parked();
        context.dispatch_action(ShowMicroservices);
        context.run_until_parked();
        context
    }

    fn location(name: &str, line: u32) -> Location {
        Location {
            path: EditorLspTestContext::root_path().join(name),
            range: lsp::Range::new(lsp::Position::new(line, 2), lsp::Position::new(line, 10)),
        }
    }

    fn index(count: usize) -> Arc<Microservices> {
        let links = ["stock-a", "stock-b"].map(|module| Link {
            module: module.into(),
            title: "StockController".into(),
            location: location(&format!("{module}/StockController.java"), 7),
        });
        let rows = (0..count)
            .map(|id| {
                let route = id % 2 == 1;
                Row {
                    module: if route { "gateway" } else { "orders" }.into(),
                    title: format!("stock-request-{id}"),
                    detail: if route { "lb://stock" } else { "GET /items" }.into(),
                    service: Some("stock".into()),
                    evidence: if route {
                        Evidence::Configuration
                    } else {
                        Evidence::Source
                    },
                    kind: if route { Kind::Route } else { Kind::Call },
                    resolution: Resolution::Ambiguous,
                    location: Some(location(
                        if route {
                            "application.yml"
                        } else {
                            "StockClient.java"
                        },
                        id as u32,
                    )),
                    links: links.to_vec(),
                }
            })
            .collect();
        Microservices::synthetic(WorktreeId::from_usize(1), rows)
    }

    fn snapshot(cx: &mut EditorLspTestContext) -> Snapshot {
        cx.update_workspace(|workspace, _, cx| ready(workspace, cx))
            .expect("microservices available")
            .expect("ready")
    }

    fn run(cx: &mut EditorLspTestContext, command: Drive) -> Snapshot {
        cx.update_workspace(|workspace, window, cx| drive(workspace, command, window, cx))
            .expect("microservices action");
        cx.run_until_parked();
        snapshot(cx)
    }

    fn update<T>(
        cx: &mut EditorLspTestContext,
        action: impl FnOnce(&mut Explorer, &mut Window, &mut Context<Explorer>) -> T,
    ) -> T {
        cx.update_workspace(|workspace, window, cx| {
            item(workspace, cx)
                .expect("explorer")
                .update(cx, |this, cx| action(this, window, cx))
        })
    }

    #[gpui::test]
    async fn reuses_tab_and_reactivates_the_exact_editor_selection(cx: &mut TestAppContext) {
        let mut cx = explorer(cx).await;
        update(&mut cx, |this, _, _| {
            assert!(this.index.is_none() && this.registry.is_none());
            assert_eq!(
                this.cursor.as_ref().map(|source| source.range.start),
                Some(lsp::Position::new(
                    0,
                    "/*😀*/ class ".encode_utf16().count() as u32
                ))
            );
        });
        cx.dispatch_action(ShowMicroservices);
        cx.run_until_parked();
        cx.update_workspace(|workspace, _, cx| {
            assert_eq!(workspace.items_of_type::<Explorer>(cx).count(), 1);
            assert!(workspace.active_item_as::<Explorer>(cx).is_some());
        });
        update(&mut cx, |this, window, cx| {
            this.navigate(Task::ready(Err(anyhow::anyhow!("unavailable"))), window, cx);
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
        update(&mut cx, |this, window, cx| {
            assert!(this.open_failed);
            this.navigate(Task::ready(Ok(location)), window, cx);
        });
        cx.run_until_parked();
        cx.update_workspace(|workspace, _, cx| {
            let (_, source) = editor_source(workspace, cx).expect("active Java editor");
            assert_eq!(source.range.start, lsp::Position::new(0, 0));
            assert!(!item(workspace, cx).expect("explorer").read(cx).open_failed);
        });
    }

    #[gpui::test]
    async fn keyboard_and_source_filters_compose_without_inheriting_old_results(
        cx: &mut TestAppContext,
    ) {
        let mut cx = explorer(cx).await;
        assert_eq!(run(&mut cx, Drive::Synthetic(index(1000))).matches, 1000);
        cx.simulate_keystrokes("end");
        assert_eq!(snapshot(&mut cx).selected, Some(999));
        cx.simulate_keystrokes("home down");
        assert_eq!(snapshot(&mut cx).selected, Some(1));
        cx.simulate_keystrokes("/");
        cx.simulate_input("stock-request-827 gateway");
        cx.run_until_parked();
        assert_eq!(snapshot(&mut cx).visible, [827]);
        cx.simulate_keystrokes("escape escape");
        cx.run_until_parked();
        assert_eq!(snapshot(&mut cx).matches, 1000);
        assert_eq!(
            run(&mut cx, Drive::Module(Some("orders".into()))).matches,
            500
        );
        assert_eq!(run(&mut cx, Drive::Kind(Some(Kind::Call))).matches, 500);
        assert_eq!(
            run(&mut cx, Drive::Evidence(Some(Evidence::Configuration))).matches,
            0
        );
        assert_eq!(snapshot(&mut cx).selected, None);
        let next = index(7);
        cx.update_workspace(|workspace, window, cx| {
            for command in [
                Drive::Synthetic(index(100)),
                Drive::Search("stock-request-72".into()),
                Drive::Synthetic(next.clone()),
                Drive::Search("stock-request-4".into()),
            ] {
                drive(workspace, command, window, cx).expect("updated search");
            }
        });
        cx.run_until_parked();
        let result = snapshot(&mut cx);
        assert!(Arc::ptr_eq(&result.index, &next));
        assert_eq!(result.visible, [4]);
        assert_eq!(result.selected, Some(4));
    }

    #[gpui::test]
    async fn shared_source_and_multiple_targets_require_explicit_selection(
        cx: &mut TestAppContext,
    ) {
        let mut cx = explorer(cx).await;
        run(&mut cx, Drive::Synthetic(index(4)));
        update(&mut cx, |this, _, cx| {
            this.preferred = None;
            this.cursor = Some(location("stock-a/StockController.java", 7));
            this.refilter(cx);
        });
        cx.run_until_parked();
        let choices = snapshot(&mut cx);
        assert_eq!(choices.matches, 4);
        assert_eq!(choices.selected, None);
        cx.simulate_keystrokes("down shift-enter");
        cx.run_until_parked();
        update(&mut cx, |this, window, _| {
            assert_eq!(this.selected(), Some(0));
            assert!(this.navigation.is_none());
            assert!(this.first_link.is_focused(window));
        });
        cx.simulate_keystrokes("escape escape");
        cx.run_until_parked();
        for (line, expected) in [(2, Some(2)), (42, None)] {
            update(&mut cx, |this, _, cx| {
                this.preferred = None;
                this.cursor = Some(location("StockClient.java", line));
                this.refilter(cx);
            });
            cx.run_until_parked();
            assert_eq!(snapshot(&mut cx).selected, expected);
        }
    }

    #[test]
    fn cursor_results_preserve_direct_hits_before_reverse_links() {
        let mut rows = index(2).rows.clone();
        let route = rows
            .last()
            .and_then(|row| row.location.clone())
            .expect("route URI");
        rows.first_mut().expect("service").links.push(Link {
            title: "stock-route".into(),
            module: "gateway".into(),
            location: route.clone(),
        });
        let model = Microservices::synthetic(WorktreeId::from_usize(1), rows);
        let (visible, selected, _) = Search::default().run(&model, Some(route), None);
        assert_eq!(visible, [1, 0]);
        assert!(selected.is_none());
    }

    #[test]
    fn profile_switch_keeps_the_call_site_when_its_service_name_changes() {
        let mut rows = index(3).rows.clone();
        let call = rows.last_mut().expect("call");
        let previous = Selection::from(&*call);
        call.title = "orders → beta".to_owned();
        call.service = Some("beta".into());
        let model = Microservices::synthetic(WorktreeId::from_usize(1), rows);
        let (_, selected, _) = Search::default().run(&model, None, Some(previous));
        assert_eq!(selected, Some(2));
    }

    #[test]
    fn profiles_preserve_order_and_ports_must_be_explicit() {
        assert_eq!(profiles("").as_deref(), Some(""));
        assert_eq!(profiles(" dev , local ").as_deref(), Some("dev,local"));
        for invalid in ["dev,,local", "dev=local", "dev:local", "dev/other"] {
            assert!(profiles(invalid).is_none());
        }
        for invalid in [
            "",
            "0",
            "-1",
            "+8080",
            "65536",
            "http://localhost",
            "1234/path",
        ] {
            assert_eq!(local_port(invalid), None);
        }
        assert_eq!(local_port("1"), Some(1));
        assert_eq!(local_port("65535"), Some(65535));
    }

    #[gpui::test]
    async fn registry_requires_a_service_explicit_port_and_confirmation(cx: &mut TestAppContext) {
        let mut context = explorer(cx).await;
        let mut rows = index(2).rows.clone();
        let route = rows.last_mut().expect("route");
        route.resolution = Resolution::External;
        run(
            &mut context,
            Drive::Synthetic(Microservices::synthetic(WorktreeId::from_usize(1), rows)),
        );
        update(&mut context, |this, window, cx| {
            assert!(this.registry.is_none());
            this.confirm(window, cx);
            this.choose_registry(Provider::Consul, window, cx);
            assert!(this.probe(cx).is_none());
            this.confirm(window, cx);
        });
        assert!(!cx.has_pending_prompt());
        run(
            &mut context,
            Drive::Prepare(Provider::Nacos, "65536".into()),
        );
        update(&mut context, |this, window, cx| this.confirm(window, cx));
        assert!(!cx.has_pending_prompt());
        run(
            &mut context,
            Drive::Prepare(Provider::Nacos, "18848".into()),
        );
        update(&mut context, |this, window, cx| {
            let probe = this.probe(cx).expect("explicit probe");
            assert_eq!(probe.provider, Provider::Nacos);
            assert_eq!(probe.port, 18848);
            assert_eq!(probe.service, "stock");
            this.confirm(window, cx);
            this.confirm(window, cx);
        });
        assert!(cx.has_pending_prompt());
        cx.simulate_prompt_answer(ui::t("Cancel"));
        context.run_until_parked();
        assert!(!cx.has_pending_prompt());
        update(&mut context, |this, window, cx| {
            assert!(matches!(
                this.registry.as_ref().map(|registry| &registry.state),
                Some(RegistryState::Idle)
            ));
            this.select(1, cx);
            this.choose_registry(Provider::Consul, window, cx);
            assert!(this.registry.is_none() && this.probe(cx).is_none());
        });
    }

    #[gpui::test]
    async fn trust_revocation_discards_the_snapshot_and_prevents_late_updates(
        cx: &mut TestAppContext,
    ) {
        let mut context = explorer(cx).await;
        let tree = update(&mut context, |this, _, _| {
            this.tree.expect("fixture worktree")
        });
        run(
            &mut context,
            Drive::Synthetic(Microservices::synthetic(tree, index(2).rows.clone())),
        );
        run(
            &mut context,
            Drive::Prepare(Provider::Consul, "18500".into()),
        );
        let sample = Observation::synthetic(Provider::Consul, "stock".into(), 18500, 2, 1, false);
        let (request, probe) = update(&mut context, |this, _, cx| {
            let probe = this.probe(cx).expect("prepared");
            this.registry.as_mut().expect("registry").state = RegistryState::Reading;
            this.received(this.request, &probe, Ok(sample.clone()), cx);
            assert!(matches!(
                this.registry.as_ref().map(|registry| &registry.state),
                Some(RegistryState::Snapshot(_))
            ));
            let store = this.project.read(cx).worktree_store();
            TrustedWorktrees::try_get_global(cx)
                .expect("trust store")
                .update(cx, |trust, cx| {
                    trust.restrict(
                        store.downgrade(),
                        [PathTrust::Worktree(tree)].into_iter().collect(),
                        cx,
                    );
                });
            (this.request, probe)
        });
        context.run_until_parked();
        update(&mut context, |this, _, cx| {
            assert!(this.registry.is_none() && this.index.is_none() && this.matches.is_empty());
            assert_eq!(
                this.message(cx),
                ui::t("Trust this worktree to explore microservices")
            );
            this.received(request, &probe, Ok(sample), cx);
            assert!(this.probe(cx).is_none());
            assert_eq!(this.registry_requests, 0);
        });
    }

    #[gpui::test]
    async fn registry_snapshots_expire_and_are_cleared_on_empty_failure_and_revocation(
        cx: &mut TestAppContext,
    ) {
        let mut cx = explorer(cx).await;
        run(&mut cx, Drive::Synthetic(index(2)));
        run(&mut cx, Drive::Prepare(Provider::Consul, "18500".into()));
        let sample = |instances, expired| {
            Observation::synthetic(
                Provider::Consul,
                "stock".into(),
                18500,
                instances,
                instances,
                expired,
            )
        };
        let receive = |cx: &mut EditorLspTestContext, result| {
            update(cx, |this, _, cx| {
                let probe = this.probe(cx).expect("prepared");
                this.registry.as_mut().expect("registry").state = RegistryState::Reading;
                this.received(this.request, &probe, result, cx);
            });
        };
        let state = |cx: &mut EditorLspTestContext| {
            update(cx, |this, _, _| {
                match &this.registry.as_ref().expect("registry").state {
                    RegistryState::Snapshot(sample) => format!("instances:{}", sample.instances),
                    RegistryState::Failed => "failed".to_owned(),
                    RegistryState::Empty => "empty".to_owned(),
                    RegistryState::Expired => "expired".to_owned(),
                    _ => "pending".to_owned(),
                }
            })
        };
        receive(&mut cx, Ok(sample(3, false)));
        cx.run_until_parked();
        assert_eq!(state(&mut cx), "instances:3");
        cx.executor().advance_clock(Duration::from_secs(60));
        cx.run_until_parked();
        assert_eq!(state(&mut cx), "expired");
        receive(&mut cx, Ok(sample(4, true)));
        assert_eq!(state(&mut cx), "expired");
        receive(&mut cx, Ok(sample(2, false)));
        receive(&mut cx, Ok(sample(0, false)));
        assert_eq!(state(&mut cx), "empty");
        receive(&mut cx, Ok(sample(2, false)));
        receive(&mut cx, Err(anyhow::anyhow!("disconnected")));
        assert_eq!(state(&mut cx), "failed");
        receive(&mut cx, Ok(sample(2, false)));
        update(&mut cx, |this, _, cx| {
            let probe = this.probe(cx).expect("prepared");
            let request = this.request;
            this.select(1, cx);
            this.received(request, &probe, Ok(sample(8, false)), cx);
            assert!(this.registry.is_none());
            this.refilter(cx);
            this.invalidate(cx);
        });
        cx.run_until_parked();
        update(&mut cx, |this, _, _| {
            assert!(
                this.registry.is_none() && this.navigation.is_none() && this.searching.is_none()
            );
            assert!(this.index.is_none() && this.matches.is_empty() && this.selected().is_none());
        });
    }
}
