use super::{State, editor_source};
use editor::actions::{SelectSpringLanguageServer, ShowSpringConfiguration};
use gpui::{
    ClickEvent, Entity, EventEmitter, FocusHandle, Focusable, FontWeight, KeyDownEvent, Modifiers,
    ScrollHandle, ScrollStrategy, Task, UniformListScrollHandle, WeakEntity, canvas, uniform_list,
};
use project::{
    Event, Project, WorktreeId,
    spring::{
        beans::Location,
        configuration::{BindingKind, ConfigurationIndex, IssueKind, Setting, Source},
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
        workspace.register_action(|workspace, _: &ShowSpringConfiguration, window, cx| {
            let project = workspace.project().clone();
            let (tree, source) =
                if let Some(active) = workspace.active_item_as::<ConfigurationExplorer>(cx) {
                    (active.read(cx).tree, None)
                } else if let Some((tree, source)) = editor_source(workspace, cx) {
                    (Some(tree), Some(source))
                } else {
                    let mut trees = project.read(cx).visible_worktrees(cx);
                    let first = trees.next().map(|tree| tree.read(cx).id());
                    (first.filter(|_| trees.next().is_none()), None)
                };
            if let Some(item) = workspace.item_of_type::<ConfigurationExplorer>(cx) {
                item.update(cx, |this, cx| this.show(tree, source, window, cx));
                workspace.activate_item(&item, true, true, window, cx);
            } else {
                let workspace_handle = cx.weak_entity();
                let item = cx.new(|cx| {
                    let mut item =
                        ConfigurationExplorer::new(workspace_handle, project, window, cx);
                    item.show(tree, source, window, cx);
                    item
                });
                workspace.add_item_to_active_pane(Box::new(item), None, true, window, cx);
            }
        });
    })
    .detach();
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Filter {
    #[default]
    All,
    Configured,
    Changed,
    Problems,
    Deprecated,
    Unknown,
    Duplicate,
    Conflict,
    Uncertain,
    Metadata,
}

impl Filter {
    const OPTIONS: [Self; 10] = [
        Self::All,
        Self::Configured,
        Self::Changed,
        Self::Problems,
        Self::Deprecated,
        Self::Unknown,
        Self::Duplicate,
        Self::Conflict,
        Self::Uncertain,
        Self::Metadata,
    ];

    fn label(self) -> &'static str {
        match self {
            Self::All => ui::t("All keys"),
            Self::Configured => ui::t("Configured"),
            Self::Changed => ui::t("Differences"),
            Self::Problems => ui::t("Diagnostics"),
            Self::Deprecated => ui::t("Deprecated keys"),
            Self::Unknown => ui::t("Unknown keys"),
            Self::Duplicate => ui::t("Duplicate keys"),
            Self::Conflict => ui::t("Conflicts"),
            Self::Uncertain => ui::t("Uncertain"),
            Self::Metadata => ui::t("Metadata only"),
        }
    }

    fn matches(self, setting: &Setting) -> bool {
        let problem = |kind| setting.problems.iter().any(|issue| issue.kind == kind);
        let configured = !setting.before.is_empty() || !setting.after.is_empty();
        match self {
            Self::All => true,
            Self::Configured => configured,
            Self::Changed => setting.changed,
            Self::Problems => !setting.problems.is_empty(),
            Self::Deprecated => setting.deprecated || problem(IssueKind::Deprecated),
            Self::Unknown => problem(IssueKind::Unknown),
            Self::Duplicate => problem(IssueKind::Duplicate),
            Self::Conflict => problem(IssueKind::Conflict),
            Self::Uncertain => setting.uncertain,
            Self::Metadata => {
                !configured
                    && setting.bindings.is_empty()
                    && setting.problems.is_empty()
                    && setting.metadata.is_some()
            }
        }
    }
}

#[derive(Default, Clone)]
struct Search {
    query: String,
    filter: Filter,
    scope: Option<Arc<BTreeSet<String>>>,
}

impl Search {
    fn active(&self) -> bool {
        self.filter != Filter::All || !self.query.is_empty() || self.scope.is_some()
    }

    fn run(
        &self,
        settings: &[Setting],
        module: &str,
        preferred: Option<&str>,
        from_cursor: bool,
    ) -> (Vec<usize>, Option<usize>) {
        let query = self.query.to_lowercase();
        let module = module.to_lowercase();
        let terms = query
            .split_whitespace()
            .filter(|term| !module.contains(term))
            .collect::<Vec<_>>();
        let mut matches = Vec::new();
        let mut unchanged = Vec::new();
        let mut inactive = Vec::new();
        let mut metadata = Vec::new();
        for (id, setting) in settings.iter().enumerate() {
            if !self.filter.matches(setting)
                || self
                    .scope
                    .as_ref()
                    .is_some_and(|keys| !keys.contains(&setting.key))
            {
                continue;
            }
            if !terms.is_empty() {
                let key = setting.key.to_lowercase();
                let environment = setting.environment.to_ascii_lowercase();
                if !terms
                    .iter()
                    .all(|term| key.contains(term) || environment.contains(term))
                {
                    continue;
                }
            }
            if setting.changed {
                matches.push(id);
            } else if Filter::Configured.matches(setting)
                || !setting.bindings.is_empty()
                || !setting.problems.is_empty()
            {
                unchanged.push(id);
            } else if setting.metadata.is_some() {
                metadata.push(id);
            } else {
                inactive.push(id);
            }
        }
        matches.append(&mut unchanged);
        matches.append(&mut inactive);
        matches.append(&mut metadata);
        // The index can have thousands of unrelated Boot metadata entries. An ambiguous
        // Java annotation or a cursor miss must not select one of them by accident.
        let ambiguous = self.scope.is_some() && matches.len() > 1;
        let row = preferred
            .and_then(|key| {
                matches
                    .iter()
                    .position(|&id| settings.get(id).is_some_and(|setting| setting.key == key))
            })
            .or_else(|| (!from_cursor && !ambiguous && !matches.is_empty()).then_some(0));
        (matches, row)
    }
}

#[derive(Default, Clone)]
struct Comparison {
    before: String,
    after: String,
    environment: String,
}

fn selected_module(
    modules: &[String],
    candidates: &[String],
    current: &str,
    explicit: Option<&str>,
) -> Option<String> {
    match candidates {
        [] => modules
            .iter()
            .find(|module| *module == current)
            .or_else(|| modules.first()),
        [only] => Some(only),
        // A shared library can belong to several applications. A display default
        // from a previous search is not an explicit choice of application.
        _ => candidates
            .iter()
            .find(|module| Some(module.as_str()) == explicit),
    }
    .cloned()
}

fn toggle_name(names: &mut String, name: &str) {
    if name.is_empty() {
        names.clear();
        return;
    }
    let mut selected = names
        .split(',')
        .filter(|value| !value.is_empty())
        .collect::<Vec<_>>();
    if let Some(index) = selected.iter().position(|value| *value == name) {
        selected.remove(index);
    } else {
        // Spring applies profile overrides in activation order, not alphabetical order.
        selected.push(name);
    }
    *names = selected.join(",");
}

fn valid_environment_name(name: &str) -> bool {
    name.len() <= 192
        && name
            .as_bytes()
            .first()
            .is_some_and(|first| first.is_ascii_uppercase() || *first == b'_')
        && name
            .bytes()
            .all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit() || byte == b'_')
}

struct VisibleMetadata<'a> {
    description: Option<&'a String>,
    default_value: Option<&'a String>,
    environment: Option<&'a String>,
}

impl<'a> VisibleMetadata<'a> {
    fn for_setting(setting: &'a Setting) -> Option<Self> {
        if setting.sensitive() {
            return None;
        }
        Some(Self {
            description: setting.description.as_ref(),
            default_value: setting.default_value.as_ref(),
            environment: valid_environment_name(&setting.environment)
                .then_some(&setting.environment),
        })
    }
}

#[derive(Clone, Copy)]
enum Section {
    Before,
    After,
    Bindings,
    Problems,
}

impl Section {
    fn id(self) -> &'static str {
        match self {
            Self::Before => "configuration-before",
            Self::After => "configuration-after",
            Self::Bindings => "configuration-bindings",
            Self::Problems => "configuration-problems",
        }
    }
}

#[derive(Default)]
struct Pages {
    before: usize,
    after: usize,
    bindings: usize,
    problems: usize,
}

impl Pages {
    fn offset(&mut self, section: Section) -> &mut usize {
        match section {
            Section::Before => &mut self.before,
            Section::After => &mut self.after,
            Section::Bindings => &mut self.bindings,
            Section::Problems => &mut self.problems,
        }
    }
}

struct ConfigurationExplorer {
    workspace: WeakEntity<Workspace>,
    project: Entity<Project>,
    tree: Option<WorktreeId>,
    state: State,
    configuration_generation: Option<u64>,
    index: Option<Arc<ConfigurationIndex>>,
    module: String,
    explicit_module: Option<String>,
    pending_modules: Vec<String>,
    comparison: Comparison,
    settings: Option<Arc<Vec<Setting>>>,
    cursor: Option<Location>,
    preferred: Option<String>,
    search: Search,
    matches: Vec<usize>,
    selected_row: Option<usize>,
    pages: Pages,
    loading: Option<Task<()>>,
    comparing: Option<Task<()>>,
    searching: Option<Task<()>>,
    navigation: Option<Task<()>>,
    request: u64,
    open_failed: bool,
    search_field: Entity<InputField>,
    focus: FocusHandle,
    list_scroll: UniformListScrollHandle,
    detail_scroll: ScrollHandle,
    compact: bool,
    #[cfg(any(test, feature = "test-support"))]
    synthetic: bool,
}

impl ConfigurationExplorer {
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
            Event::Closed | Event::RemoteIdChanged(_) => {
                this.show(None, None, window, cx);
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
            InputField::new(window, cx, ui::t("Search module or key…"))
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
                                if query != this.search.query {
                                    this.search.query = query;
                                    this.refilter(false, cx);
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
            state: State::Stale,
            configuration_generation: None,
            index: None,
            module: String::new(),
            explicit_module: None,
            pending_modules: Vec::new(),
            comparison: Comparison::default(),
            settings: None,
            cursor: None,
            preferred: None,
            search: Search::default(),
            matches: Vec::new(),
            selected_row: None,
            pages: Pages::default(),
            loading: None,
            comparing: None,
            searching: None,
            navigation: None,
            request: 0,
            open_failed: false,
            search_field,
            focus: cx.focus_handle(),
            list_scroll: UniformListScrollHandle::new(),
            detail_scroll: ScrollHandle::new(),
            compact: false,
            #[cfg(any(test, feature = "test-support"))]
            synthetic: false,
        }
    }

    fn clear_search(&mut self, window: &mut Window, cx: &mut App) {
        if self.search.scope.is_some() {
            self.cursor = None;
        }
        self.search = Search::default();
        self.search_field
            .read(cx)
            .editor()
            .clone()
            .clear(window, cx);
    }

    fn show(
        &mut self,
        tree: Option<WorktreeId>,
        source: Option<Location>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if tree != self.tree {
            self.module.clear();
            self.explicit_module = None;
            self.comparison = Comparison::default();
        }
        if tree != self.tree || source.is_some() {
            self.clear_search(window, cx);
            self.cursor = source;
            self.preferred = None;
        }
        self.tree = tree;
        self.reload(cx);
    }

    fn state(&self, cx: &App) -> (State, Option<u64>) {
        let project = self.project.read(cx);
        if let Some(tree) = self.tree
            && let Some(trust) = TrustedWorktrees::try_get_global(cx)
            && trust
                .read(cx)
                .restricted_worktrees(&project.worktree_store(), cx)
                .iter()
                .any(|(id, _)| *id == tree)
        {
            return (
                State::Message(ui::t("Trust this worktree to explore Spring configuration")),
                None,
            );
        }
        let state = State::read(project, self.tree, cx);
        let generation = self
            .tree
            .and_then(|tree| project.spring_project(tree))
            .map(|spring| spring.configuration_generation());
        (state, generation)
    }

    fn is_current(&self, cx: &App) -> bool {
        #[cfg(any(test, feature = "test-support"))]
        if self.synthetic {
            return true;
        }
        let (state, generation) = self.state(cx);
        self.state.matches(&state) && generation == self.configuration_generation
    }

    fn sync(&mut self, cx: &mut Context<Self>) {
        if self.tree.is_some() && !self.is_current(cx) {
            self.reload(cx);
        }
    }

    fn cancel_selection(&mut self) {
        self.request = self.request.wrapping_add(1);
        self.navigation = None;
        self.open_failed = false;
        self.selected_row = None;
        self.pages = Pages::default();
    }

    fn invalidate(&mut self, cx: &mut Context<Self>) {
        self.cancel_selection();
        self.loading = None;
        self.comparing = None;
        self.searching = None;
        self.index = None;
        self.pending_modules.clear();
        self.settings = None;
        self.matches.clear();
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
        let (Some(tree), State::Indexed(beans, _)) = (self.tree, &self.state) else {
            return;
        };
        let beans = beans.clone();
        let request = self.request;
        let task = self
            .project
            .update(cx, |project, cx| project.spring_configuration(tree, cx));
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
                    && Arc::ptr_eq(&beans, &index.index)
                    && Some(index.generation) == this.configuration_generation
                {
                    this.set_index(index, cx);
                } else {
                    cx.notify();
                }
            })
            .log_err();
        }));
    }

    fn set_index(&mut self, index: Arc<ConfigurationIndex>, cx: &mut Context<Self>) {
        let mut candidates = self
            .cursor
            .as_ref()
            .map(|source| index.modules_for(&source.path))
            .unwrap_or_default();
        candidates.retain(|module| index.modules.contains(module));
        let module = selected_module(
            &index.modules,
            &candidates,
            &self.module,
            self.explicit_module.as_deref(),
        );
        self.index = Some(index);
        let Some(module) = module else {
            self.pending_modules = candidates;
            self.module.clear();
            self.comparison.environment.clear();
            self.settings = Some(Arc::default());
            cx.notify();
            return;
        };
        if module != self.module {
            self.comparison.environment.clear();
        }
        self.module = module;
        self.compare(cx);
    }

    fn available_modules<'a>(&'a self, index: &'a ConfigurationIndex) -> &'a [String] {
        if self.pending_modules.is_empty() {
            &index.modules
        } else {
            &self.pending_modules
        }
    }

    fn compare(&mut self, cx: &mut Context<Self>) {
        let Some(index) = self.index.clone() else {
            return;
        };
        self.cancel_selection();
        self.searching = None;
        self.settings = None;
        self.matches.clear();
        cx.notify();
        let module = self.module.clone();
        let comparison = self.comparison.clone();
        let cursor = self.cursor.clone();
        let request = self.request;
        let task = cx.background_spawn(async move {
            let settings = index.compare(
                &module,
                &comparison.before,
                &comparison.after,
                &comparison.environment,
            );
            let hits = cursor.map(|source| index.at(&source.path, source.range.start));
            (settings, hits)
        });
        self.comparing = Some(cx.spawn(async move |this, cx| {
            let (settings, hits) = task.await;
            this.update(cx, |this, cx| {
                if this.request != request {
                    return;
                }
                this.comparing = None;
                if !this.is_current(cx) {
                    this.sync(cx);
                    return;
                }
                let Ok(settings) = settings else {
                    cx.notify();
                    return;
                };
                let hits = hits.filter(|_| this.cursor.is_some());
                let from_cursor = hits.is_some();
                if let Some(hits) = hits {
                    let mut keys = hits.into_iter().collect::<BTreeSet<_>>();
                    if keys.len() > 1 {
                        // Retain the cursor while pinned so a refreshed index resolves
                        // the annotation again, even if the old keys still exist elsewhere.
                        this.preferred = this.preferred.take().filter(|key| keys.contains(key));
                        this.search.scope = Some(Arc::new(keys));
                    } else {
                        this.cursor = None;
                        this.preferred = keys.pop_first();
                        this.search.scope = None;
                    }
                }
                this.settings = Some(Arc::new(settings));
                this.refilter(from_cursor, cx);
            })
            .log_err();
        }));
    }

    fn refilter(&mut self, from_cursor: bool, cx: &mut Context<Self>) {
        cx.notify();
        let Some(settings) = self.settings.clone() else {
            return;
        };
        self.cancel_selection();
        self.matches.clear();
        let request = self.request;
        let search = self.search.clone();
        let module = self.module.clone();
        let preferred = self.preferred.clone();
        let task = cx.background_spawn(async move {
            search.run(&settings, &module, preferred.as_deref(), from_cursor)
        });
        self.searching = Some(cx.spawn(async move |this, cx| {
            let (matches, row) = task.await;
            this.update(cx, |this, cx| {
                if this.request != request {
                    return;
                }
                this.searching = None;
                if !this.is_current(cx) {
                    this.sync(cx);
                    return;
                }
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

    fn selected(&self) -> Option<usize> {
        self.matches.get(self.selected_row?).copied()
    }

    fn setting(&self) -> Option<&Setting> {
        self.settings.as_ref()?.get(self.selected()?)
    }

    fn select_row(&mut self, row: usize, cx: &mut Context<Self>) {
        if row >= self.matches.len() {
            return;
        }
        self.cancel_selection();
        self.selected_row = Some(row);
        self.preferred = self.setting().map(|setting| setting.key.clone());
        self.detail_scroll.set_offset(Default::default());
        self.list_scroll
            .scroll_to_item(row, ScrollStrategy::Nearest);
        cx.notify();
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
            project.open_configuration_location(tree, index, location, cx)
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
                // Activating a different tab synchronously deactivates this item.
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

fn profile_label(after: bool, names: &str) -> String {
    let side = if after { "B" } else { "A" };
    let names = if names.is_empty() {
        ui::t("Default")
    } else {
        names
    };
    format!("{side}  ·  {names}")
}

fn issue_label(kind: IssueKind) -> &'static str {
    match kind {
        IssueKind::Deprecated => ui::t("Deprecated key"),
        IssueKind::Unknown => ui::t("Unknown key"),
        IssueKind::Duplicate => ui::t("Duplicate key"),
        IssueKind::Conflict => ui::t("Conflict"),
        IssueKind::Parse => ui::t("Could not parse configuration"),
        IssueKind::Type => ui::t("Property type mismatch"),
        IssueKind::Unsupported => ui::t("Unsupported configuration"),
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

fn source_directory(source: &Source) -> Option<&str> {
    source.location.as_ref()?;
    let (directory, _) = source.path_label.rsplit_once(['/', '\\'])?;
    Some(directory)
}

fn common_directory(setting: &Setting) -> Option<&str> {
    let mut directories = setting
        .before
        .iter()
        .chain(&setting.after)
        .filter_map(source_directory);
    let first = directories.next()?;
    directories
        .all(|directory| directory == first)
        .then_some(first)
}

fn primary_source(setting: &Setting) -> Option<&Location> {
    setting
        .after
        .first()
        .and_then(|source| source.location.as_ref())
        .or_else(|| setting.before.first()?.location.as_ref())
        .or_else(|| setting.problems.first().map(|problem| &problem.location))
}

fn java_source(setting: &Setting) -> Option<&Location> {
    setting
        .bindings
        .iter()
        .find(|binding| matches!(binding.kind, BindingKind::Field | BindingKind::Value))
        .or_else(|| setting.bindings.first())
        .map(|binding| &binding.location)
}

impl ConfigurationExplorer {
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

    fn menu<T: Clone + 'static>(
        &self,
        id: &'static str,
        icon: IconName,
        label: String,
        options: Vec<(String, T, bool)>,
        change: fn(&mut Self, T, &mut Window, &mut Context<Self>),
        cx: &Context<Self>,
    ) -> Div {
        let owner = cx.weak_entity();
        let request = self.request;
        let menu = PopoverMenu::new(id)
            .trigger_with_tooltip(
                Button::new((id, 0usize), label.clone())
                    .start_icon(Icon::new(icon).size(IconSize::Small).color(Color::Muted))
                    .end_icon(Icon::new(IconName::ChevronDown).size(IconSize::XSmall))
                    .label_size(LabelSize::Small)
                    .tab_index(0_isize)
                    .disabled(options.is_empty())
                    .truncate(true),
                Tooltip::text(label),
            )
            .menu(move |window, cx| {
                Some(ContextMenu::build(window, cx, |mut menu, _, _| {
                    for (name, value, selected) in &options {
                        let owner = owner.clone();
                        let value = value.clone();
                        menu = menu.toggleable_entry(
                            name.clone(),
                            *selected,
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
            .max_w(rems(15.))
            .overflow_hidden()
            .child(menu)
    }

    fn change_module(&mut self, module: String, cx: &mut Context<Self>) {
        self.explicit_module = Some(module.clone());
        if self.module != module {
            self.module = module;
            if self.pending_modules.is_empty() {
                self.cursor = None;
            }
            self.pending_modules.clear();
            self.search.scope = None;
            self.comparison.environment.clear();
            self.compare(cx);
        }
    }

    fn profile_menu(&self, index: &ConfigurationIndex, after: bool, cx: &Context<Self>) -> Div {
        let names = if after {
            &self.comparison.after
        } else {
            &self.comparison.before
        };
        let options = std::iter::once((
            ui::t("Default").to_owned(),
            (after, String::new()),
            names.is_empty(),
        ))
        .chain(index.profiles.iter().map(|name| {
            let selected = names.split(',').any(|value| value == name);
            (name.clone(), (after, name.clone()), selected)
        }))
        .collect();
        self.menu(
            if after {
                "configuration-profile-b"
            } else {
                "configuration-profile-a"
            },
            IconName::ListTree,
            profile_label(after, names),
            options,
            |this, (after, name), _, cx| {
                let profiles = if after {
                    &mut this.comparison.after
                } else {
                    &mut this.comparison.before
                };
                toggle_name(profiles, &name);
                this.compare(cx);
            },
            cx,
        )
    }

    fn toolbar(&self, cx: &Context<Self>) -> Div {
        let trees = self
            .project
            .read(cx)
            .visible_worktrees(cx)
            .map(|tree| {
                let tree = tree.read(cx);
                (
                    tree.root_name().to_string(),
                    tree.id(),
                    Some(tree.id()) == self.tree,
                )
            })
            .collect::<Vec<_>>();
        let name = trees
            .iter()
            .find(|(_, _, active)| *active)
            .map(|(name, _, _)| name.clone())
            .unwrap_or_else(|| ui::t("Choose worktree").to_owned());
        let limited = self.index.as_ref().is_some_and(|index| index.limited);
        let partial = matches!(self.state, State::Indexed(_, true))
            || self.index.as_ref().is_some_and(|index| index.omitted > 0);
        let mut toolbar = h_flex()
            .w_full()
            .min_w_0()
            .flex_none()
            .gap_1()
            .px_2()
            .py_1()
            .flex_wrap()
            .border_b_1()
            .border_color(cx.theme().colors().border)
            .child(self.menu(
                "configuration-tree",
                IconName::Folder,
                name,
                trees,
                |this, tree, window, cx| this.show(Some(tree), None, window, cx),
                cx,
            ));
        if let Some(index) = &self.index {
            let modules = self
                .available_modules(index)
                .iter()
                .map(|module| (module.clone(), module.clone(), module == &self.module))
                .collect();
            let name = if self.module.is_empty() {
                ui::t("Select module").to_owned()
            } else {
                self.module.clone()
            };
            toolbar = toolbar.child(self.menu(
                "configuration-module",
                IconName::Box,
                name,
                modules,
                |this, module, _, cx| this.change_module(module, cx),
                cx,
            ));
        }
        if let Some(index) = &self.index
            && !self.module.is_empty()
        {
            toolbar = toolbar.child(
                div().id("configuration-profile-label").px_1()
                    .tooltip(Tooltip::text(ui::t("Static comparison in activation order. Maven and Gradle build settings are separate.")))
                    .child(sublabel(ui::t("Spring profiles"))),
            )
            .child(self.profile_menu(index, false, cx))
            .child(Icon::new(IconName::ArrowRight).size(IconSize::Small).color(Color::Muted))
            .child(self.profile_menu(index, true, cx));
            if !self.comparison.environment.is_empty() {
                let count = self.comparison.environment.split(',').count();
                let clear = ui::t("Clear simulated variables");
                toolbar = toolbar.child(
                    Button::new(
                        "configuration-clear-environment",
                        format!("{} ({count})", ui::t("Environment variables")),
                    )
                    .end_icon(Icon::new(IconName::Close).size(IconSize::XSmall))
                    .label_size(LabelSize::Small)
                    .aria_label(clear)
                    .tab_index(0_isize)
                    .tooltip(Tooltip::text(format!(
                        "{clear}\n{}",
                        self.comparison.environment
                    )))
                    .toggle_state(true)
                    .on_click(self.current_click(cx, |this, _, _, cx| {
                        this.comparison.environment.clear();
                        this.compare(cx);
                    })),
                );
            }
        }
        toolbar
            .when(limited, |row| {
                row.child(sublabel(ui::t("Could not read configuration files")).color(Color::Error))
            })
            .when(!limited && partial, |row| {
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
                icon_button(
                    "configuration-refresh",
                    IconName::RotateCw,
                    if limited {
                        ui::t("Retry")
                    } else {
                        ui::t("Refresh")
                    },
                )
                .on_click(cx.listener(|this, _, _, cx| this.reload(cx))),
            )
    }

    fn filters(&self, cx: &Context<Self>) -> Div {
        let filters = Filter::OPTIONS
            .into_iter()
            .map(|filter| {
                (
                    filter.label().to_owned(),
                    filter,
                    filter == self.search.filter,
                )
            })
            .collect();
        let count = self.settings.as_ref().map_or(0, |settings| settings.len());
        h_flex()
            .w_full()
            .min_w_0()
            .gap_1()
            .flex_wrap()
            .child(self.menu(
                "configuration-filter",
                IconName::Filter,
                self.search.filter.label().to_owned(),
                filters,
                |this, filter, _, cx| {
                    this.search.filter = filter;
                    this.refilter(false, cx);
                },
                cx,
            ))
            .when(self.search.scope.is_some(), |row| {
                row.child(
                    Button::new("configuration-unpin", ui::t("At cursor"))
                        .end_icon(Icon::new(IconName::Close).size(IconSize::XSmall))
                        .label_size(LabelSize::Small)
                        .tab_index(0_isize)
                        .toggle_state(true)
                        .aria_label(ui::t("Remove cursor filter"))
                        .tooltip(Tooltip::text(ui::t("Remove cursor filter")))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.cursor = None;
                            this.search.scope = None;
                            this.refilter(false, cx);
                        })),
                )
            })
            .child(div().flex_1())
            .when(self.search.active(), |row| {
                row.child(
                    icon_button(
                        "configuration-reset",
                        IconName::Close,
                        ui::t("Clear filters"),
                    )
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.clear_search(window, cx);
                        this.refilter(false, cx);
                    })),
                )
            })
            .child(sublabel(format!("{} / {count}", self.matches.len())))
    }

    fn list_item(&self, row: usize, window: &Window, cx: &Context<Self>) -> Option<ListItem> {
        let id = *self.matches.get(row)?;
        let setting = self.settings.as_ref()?.get(id)?;
        let selected = self.selected_row == Some(row);
        let label = setting
            .problems
            .first()
            .map(|issue| issue_label(issue.kind))
            .or_else(|| setting.deprecated.then(|| ui::t("Deprecated key")))
            .or_else(|| setting.uncertain.then(|| ui::t("Uncertain")));
        let hint = label
            .or_else(|| {
                setting
                    .after
                    .first()
                    .or_else(|| setting.before.first())
                    .map(|source| source.name.as_str())
            })
            .or(setting.ty.as_deref())
            .unwrap_or_else(|| ui::t("Unknown"));
        let color = if label.is_some() {
            Color::Warning
        } else {
            Color::Muted
        };
        let kind = if setting.changed {
            IconName::Diff
        } else if Filter::Metadata.matches(setting) {
            IconName::Book
        } else {
            IconName::FileTextOutlined
        };
        let hint = if setting.changed {
            format!("{}  ·  {hint}", ui::t("Changed"))
        } else {
            hint.to_owned()
        };
        let tooltip = format!("{}\n{hint}", setting.key);
        Some(
            ListItem::new(("configuration-key", id))
                .inset(true)
                .rounded()
                .height(rems(3.1))
                .aria_role(gpui::Role::Button)
                .aria_label(tooltip.clone())
                .aria_keyshortcuts("Enter Shift+Enter")
                .tooltip(Tooltip::text(tooltip))
                .toggle_state(selected)
                .when(selected && self.focus.is_focused(window), |entry| {
                    entry.aria_active_descendant()
                })
                .start_slot(
                    Icon::new(kind)
                        .size(IconSize::Small)
                        .color(if setting.changed {
                            Color::Accent
                        } else {
                            Color::Muted
                        }),
                )
                .child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .overflow_hidden()
                        .child(Label::new(setting.key.clone()).buffer_font(cx).truncate())
                        .child(sublabel(hint).color(color)),
                )
                .when(label.is_some(), |entry| {
                    entry.end_slot(
                        Icon::new(if setting.uncertain && setting.problems.is_empty() {
                            IconName::CircleHelp
                        } else {
                            IconName::Warning
                        })
                        .size(IconSize::Small)
                        .color(Color::Warning),
                    )
                })
                .on_click(self.current_click(cx, move |this, event, window, cx| {
                    this.focus.focus(window, cx);
                    if !selected {
                        this.select_row(row, cx);
                    }
                    if event.click_count() == 2 {
                        this.open_selection(false, window, cx);
                    }
                })),
        )
    }

    fn sidebar(&self, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let list = uniform_list(
            "spring-configuration-list",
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
                    .h(relative(0.34))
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

impl ConfigurationExplorer {
    fn section<T>(
        &self,
        section: Section,
        heading: impl Into<SharedString>,
        items: &[T],
        cx: &Context<Self>,
        render: impl Fn(usize, &T) -> Div,
    ) -> Div {
        const PAGE: usize = 6;
        let offset = match section {
            Section::Before => self.pages.before,
            Section::After => self.pages.after,
            Section::Bindings => self.pages.bindings,
            Section::Problems => self.pages.problems,
        };
        let total = items.len();
        let end = offset.saturating_add(PAGE).min(total);
        let page_button = |next: bool| {
            let (icon, label, disabled) = if next {
                (IconName::ChevronRight, ui::t("Next page"), end >= total)
            } else {
                (IconName::ChevronLeft, ui::t("Previous page"), offset == 0)
            };
            icon_button(("configuration-page", usize::from(next)), icon, label)
                .icon_size(IconSize::Small)
                .disabled(disabled)
                .on_click(self.current_click(cx, move |this, _, _, cx| {
                    let offset = this.pages.offset(section);
                    if next && *offset + PAGE < total {
                        *offset += PAGE;
                    } else if !next {
                        *offset = offset.saturating_sub(PAGE);
                    }
                    cx.notify();
                }))
        };
        let heading = heading.into();
        let title = h_flex()
            .id(section.id())
            .min_w_0()
            .w_full()
            .gap_1()
            .h_7()
            .border_b_1()
            .border_color(cx.theme().colors().border_variant)
            .tooltip(Tooltip::text(heading.clone()))
            .child(
                Label::new(heading)
                    .weight(FontWeight::MEDIUM)
                    .size(LabelSize::Small)
                    .truncate(),
            )
            .child(div().flex_1())
            .when(total > PAGE, |row| {
                row.child(sublabel(format!("{}–{end} / {total}", offset + 1)))
                    .child(page_button(false))
                    .child(page_button(true))
            });
        v_flex()
            .w_full()
            .min_w_0()
            .gap_1()
            .child(title)
            .when(items.is_empty(), |section| {
                let message = if self.index.as_ref().is_some_and(|index| index.limited) {
                    ui::t("Unknown")
                } else {
                    ui::t("No active source")
                };
                section.child(div().py_1().child(sublabel(message)))
            })
            .children(
                items
                    .iter()
                    .enumerate()
                    .skip(offset)
                    .take(PAGE)
                    .map(|(position, item)| render(position, item)),
            )
    }

    fn location_button(
        &self,
        section: Section,
        position: usize,
        title: &str,
        location: &Location,
        cx: &Context<Self>,
    ) -> Button {
        let location = location.clone();
        let file = file_line(&location);
        let tooltip = format!("{title}\n{file}");
        Button::new((section.id(), position), file)
            .color(Color::Accent)
            .label_size(LabelSize::Small)
            .tab_index(0_isize)
            .truncate(true)
            .aria_label(tooltip.clone())
            .tooltip(Tooltip::text(tooltip))
            .on_click(self.current_click(cx, move |this, _, window, cx| {
                this.open(location.clone(), window, cx);
            }))
    }

    fn sources(
        &self,
        after: bool,
        sources: &[Source],
        show_directories: bool,
        cx: &Context<Self>,
    ) -> Div {
        let (section, profiles) = if after {
            (Section::After, &self.comparison.after)
        } else {
            (Section::Before, &self.comparison.before)
        };
        self.section(
            section,
            profile_label(after, profiles),
            sources,
            cx,
            |position, source| {
                let mut row = h_flex()
                    .w_full()
                    .min_w_0()
                    .min_h(rems(1.8))
                    .rounded_sm()
                    .gap_1()
                    .px_1()
                    .when(position == 0, |row| {
                        row.bg(cx.theme().colors().element_selected.opacity(0.55))
                    })
                    .child(sublabel((position + 1).to_string()).buffer_font(cx));
                if let Some(location) = &source.location {
                    let mut title = source.path_label.clone();
                    if source.document > 1 {
                        title.push_str(&format!("  ·  #{}", source.document));
                    }
                    if let Some(profile) = &source.profile {
                        title.push_str(&format!("  ·  {profile}"));
                    }
                    row = row.child(
                        div()
                            .min_w_0()
                            .overflow_hidden()
                            .child(self.location_button(section, position, &title, location, cx)),
                    );
                    if source.document > 1 {
                        row = row.child(sublabel(format!("#{}", source.document)));
                    }
                    if let Some(profile) = &source.profile {
                        row = row.child(sublabel(profile.clone()));
                    }
                    if show_directories && let Some(directory) = source_directory(source) {
                        row = v_flex()
                            .w_full()
                            .min_w_0()
                            .child(row)
                            .child(div().px_2().child(sublabel(directory.to_owned())));
                    }
                    row
                } else {
                    row.child(
                        Icon::new(IconName::Terminal)
                            .size(IconSize::Small)
                            .color(Color::Muted),
                    )
                    .child(
                        sublabel(source.name.clone())
                            .buffer_font(cx)
                            .color(Color::Accent),
                    )
                }
            },
        )
    }

    fn bindings(&self, setting: &Setting, cx: &Context<Self>) -> Div {
        self.section(
            Section::Bindings,
            ui::t("Java bindings"),
            &setting.bindings,
            cx,
            |position, binding| {
                let label = match binding.kind {
                    BindingKind::Field => ui::t("Field"),
                    BindingKind::Value => "@Value",
                    BindingKind::Prefix => "@ConfigurationProperties",
                    BindingKind::Enable => "@EnableConfigurationProperties",
                    BindingKind::PropertySource => "@PropertySource",
                };
                let tooltip = match &binding.ty {
                    Some(ty) => format!("{label}  ·  {ty}"),
                    None => label.to_owned(),
                };
                h_flex()
                    .min_w_0()
                    .w_full()
                    .flex_wrap()
                    .gap_1()
                    .child(
                        h_flex()
                            .id(("configuration-binding-type", position))
                            .gap_2()
                            .min_w_0()
                            .tooltip(Tooltip::text(tooltip.clone()))
                            .child(sublabel(label).color(Color::Default))
                            .when_some(binding.ty.clone(), |row, ty| {
                                row.child(sublabel(ty).buffer_font(cx))
                            }),
                    )
                    .child(div().flex_1())
                    .child(self.location_button(
                        Section::Bindings,
                        position,
                        &tooltip,
                        &binding.location,
                        cx,
                    ))
            },
        )
    }

    fn metadata(
        &self,
        setting: &Setting,
        visible: Option<&VisibleMetadata<'_>>,
        cx: &Context<Self>,
    ) -> Div {
        let mut details = v_flex().gap_1().min_w_0().w_full().child(
            h_flex()
                .min_w_0()
                .gap_2()
                .w_full()
                .flex_wrap()
                .child(
                    div()
                        .id("configuration-title")
                        .min_w_0()
                        .tooltip(Tooltip::text(setting.key.clone()))
                        .child(
                            Label::new(setting.key.clone())
                                .buffer_font(cx)
                                .size(LabelSize::Large)
                                .weight(FontWeight::SEMIBOLD)
                                .truncate(),
                        ),
                )
                .when(setting.changed, |row| {
                    row.child(
                        sublabel(ui::t("Changed"))
                            .color(Color::Accent)
                            .weight(FontWeight::MEDIUM),
                    )
                })
                .when(setting.uncertain, |row| {
                    row.child(sublabel(ui::t("Uncertain")).color(Color::Warning))
                })
                .when(setting.deprecated, |row| {
                    row.child(sublabel(ui::t("Deprecated key")).color(Color::Warning))
                }),
        );
        if let Some(replacement) = &setting.replacement {
            details = details.child(
                h_flex()
                    .min_w_0()
                    .gap_2()
                    .child(
                        Icon::new(IconName::ArrowRight)
                            .size(IconSize::Small)
                            .color(Color::Muted),
                    )
                    .child(sublabel(ui::t("Replacement key")))
                    .child(
                        sublabel(replacement.clone())
                            .buffer_font(cx)
                            .color(Color::Default),
                    ),
            );
        }
        let default_value = visible.and_then(|metadata| metadata.default_value);
        if setting.ty.is_some() || default_value.is_some() || setting.metadata.is_some() {
            let fact = |label: &'static str, text: &str, full_text: &str| {
                h_flex()
                    .id(label)
                    .min_w_0()
                    .gap_1()
                    .tooltip(Tooltip::text(format!("{label}  ·  {full_text}")))
                    .child(div().flex_none().child(sublabel(label)))
                    .child(
                        div().min_w_0().overflow_hidden().child(
                            sublabel(text.to_owned())
                                .buffer_font(cx)
                                .color(Color::Default),
                        ),
                    )
            };
            let mut labels = h_flex().min_w_0().w_full().gap_2().flex_wrap();
            if let Some(ty) = &setting.ty {
                labels = labels.child(fact(ui::t("Property type"), ty, ty));
            }
            if let Some(value) = default_value {
                labels = labels.child(fact(ui::t("Default value"), value, value));
            }
            if let Some(path) = &setting.metadata {
                let filename = path.rsplit(['/', '\\']).next().unwrap_or(path);
                labels = labels.child(fact(ui::t("Configuration metadata"), filename, path));
            }
            details = details.child(labels);
        }
        if let Some(description) = visible.and_then(|metadata| metadata.description) {
            details = details.child(
                div()
                    .id("configuration-description")
                    .min_w_0()
                    .tooltip(Tooltip::text(description.clone()))
                    .child(
                        Label::new(description.clone())
                            .size(LabelSize::Small)
                            .line_clamp(3),
                    ),
            );
        }
        details
    }

    fn details(&self, setting: &Setting, cx: &Context<Self>) -> Div {
        let visible = VisibleMetadata::for_setting(setting);
        let mut detail = v_flex()
            .w_full()
            .min_w_0()
            .flex_none()
            .gap_2()
            .px_4()
            .py_3()
            .child(self.metadata(setting, visible.as_ref(), cx));
        if !setting.problems.is_empty() {
            detail = detail.child(self.section(
                Section::Problems,
                ui::t("Diagnostics"),
                &setting.problems,
                cx,
                |position, problem| {
                    let label = issue_label(problem.kind);
                    h_flex()
                        .w_full()
                        .min_w_0()
                        .gap_1()
                        .flex_wrap()
                        .child(
                            Icon::new(IconName::Warning)
                                .size(IconSize::Small)
                                .color(Color::Warning),
                        )
                        .child(sublabel(label).color(Color::Warning))
                        .child(div().flex_1())
                        .child(self.location_button(
                            Section::Problems,
                            position,
                            label,
                            &problem.location,
                            cx,
                        ))
                },
            ));
        }
        let mut source_header = h_flex()
            .min_w_0()
            .gap_2()
            .flex_wrap()
            .child(sublabel(ui::t("Sources in priority order")).weight(FontWeight::MEDIUM))
            .child(div().flex_1());
        if visible.is_none() {
            source_header = source_header.child(
                h_flex()
                    .gap_1()
                    .min_w_0()
                    .child(
                        Icon::new(IconName::Lock)
                            .size(IconSize::Small)
                            .color(Color::Muted),
                    )
                    .child(sublabel(ui::t("Sensitive key. Simulation disabled."))),
            );
        } else if let Some(name) = visible.and_then(|metadata| metadata.environment).cloned() {
            let selected = self
                .comparison
                .environment
                .split(',')
                .any(|value| value == name);
            let action = if selected {
                ui::t("Remove from B")
            } else {
                ui::t("Simulate in B")
            };
            let tooltip = format!(
                "{action}  ·  {name}\n{}",
                ui::t("Only the variable name is used. No environment values are read.")
            );
            source_header = source_header.child(
                Button::new("configuration-environment", format!("{action}  ·  {name}"))
                    .label_size(LabelSize::Small)
                    .start_icon(Icon::new(IconName::Terminal).size(IconSize::Small))
                    .toggle_state(selected)
                    .tab_index(0_isize)
                    .truncate(true)
                    .aria_label(tooltip.clone())
                    .tooltip(Tooltip::text(tooltip))
                    .on_click(self.current_click(cx, move |this, _, _, cx| {
                        toggle_name(&mut this.comparison.environment, &name);
                        this.compare(cx);
                    })),
            );
        }
        let directory = common_directory(setting);
        detail = detail.child(
            v_flex()
                .gap_1()
                .w_full()
                .min_w_0()
                .child(source_header)
                .when_some(directory, |column, directory| {
                    column.child(
                        div()
                            .id("configuration-root")
                            .min_w_0()
                            .tooltip(Tooltip::text(directory.to_owned()))
                            .child(sublabel(directory.to_owned())),
                    )
                })
                .child(
                    div()
                        .flex()
                        .gap_3()
                        .min_w_0()
                        .w_full()
                        .items_start()
                        .when(self.compact, |row| row.flex_col())
                        .children([false, true].into_iter().map(|after| {
                            let sources = if after {
                                &setting.after
                            } else {
                                &setting.before
                            };
                            div()
                                .min_w_0()
                                .when(self.compact, |column| column.w_full())
                                .when(!self.compact, |column| column.flex_1())
                                .child(self.sources(after, sources, directory.is_none(), cx))
                        })),
                ),
        );
        if !setting.bindings.is_empty() {
            detail = detail.child(self.bindings(setting, cx));
        }
        detail
    }
}

impl ConfigurationExplorer {
    fn open_selection(&mut self, java: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(setting) = self.setting() else {
            return;
        };
        let location = if java {
            java_source(setting)
        } else {
            primary_source(setting).or_else(|| java_source(setting))
        };
        if let Some(location) = location {
            self.open(location.clone(), window, cx);
        }
    }

    fn key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let key = event.keystroke.key.as_str();
        let java = key == "enter" && event.keystroke.modifiers == Modifiers::shift();
        if event.keystroke.modifiers.modified() && !java {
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
                self.refilter(false, cx);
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
                    if self.selected_row != Some(row) {
                        self.select_row(row, cx);
                    }
                }
                "enter" => self.open_selection(java, window, cx),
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
            return ui::t("Choose a worktree to explore Spring configuration");
        }
        match &self.state {
            State::Message(message) => message,
            State::Stale => ui::t("Spring results are out of date"),
            State::Configure => ui::t("Set lsp.spring-boot.settings.server_jar or select a JAR"),
            State::Failed => ui::t("Spring Tools failed"),
            State::Indexed(..) => match &self.index {
                None if self.loading.is_some() => ui::t("Indexing Spring configuration…"),
                None => ui::t("Could not index Spring configuration"),
                Some(index) if index.modules.is_empty() => ui::t("No Spring modules detected"),
                Some(_) if !self.pending_modules.is_empty() => {
                    ui::t("Select an application module for this configuration")
                }
                Some(_) if self.comparing.is_some() => ui::t("Comparing profiles…"),
                Some(_) if self.settings.is_none() => ui::t(
                    "Could not compare profiles. Check the selected profiles and variable names.",
                ),
                Some(_) if self.searching.is_some() => ui::t("Searching…"),
                Some(_)
                    if self
                        .settings
                        .as_ref()
                        .is_some_and(|settings| settings.is_empty()) =>
                {
                    ui::t("No Spring configuration keys found")
                }
                Some(_) if self.matches.is_empty() => ui::t("No matches"),
                Some(_) if self.search.scope.is_some() => {
                    ui::t("Select a configuration key at the cursor")
                }
                Some(_) => ui::t("No Spring configuration key at the cursor"),
            },
        }
    }

    fn empty(&self, cx: &Context<Self>) -> Div {
        let failed = matches!(self.state, State::Failed);
        let retry = matches!(self.state, State::Indexed(..))
            && self.loading.is_none()
            && self.index.is_none();
        let invalid = self
            .index
            .as_ref()
            .is_some_and(|index| !index.modules.is_empty())
            && self.comparing.is_none()
            && self.settings.is_none();
        v_flex()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .p_3()
            .gap_2()
            .items_center()
            .justify_center()
            .child(
                Icon::new(IconName::Settings)
                    .size(IconSize::Custom(rems(1.5)))
                    .color(Color::Muted),
            )
            .child(
                Label::new(self.message())
                    .color(if failed || retry || invalid {
                        Color::Error
                    } else {
                        Color::Muted
                    })
                    .text_center()
                    .line_clamp(3),
            )
            .when(failed || matches!(self.state, State::Configure), |column| {
                column.child(
                    Button::new(
                        "configuration-select-tools",
                        ui::t("Select Spring Tools JAR"),
                    )
                    .style(ButtonStyle::Outlined)
                    .tab_index(0_isize)
                    .on_click(|_, window, cx| {
                        window.dispatch_action(Box::new(SelectSpringLanguageServer), cx)
                    }),
                )
            })
            .when(failed || retry, |column| {
                column.child(
                    Button::new("configuration-retry", ui::t("Retry"))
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
            .when(invalid, |column| {
                column.child(
                    Button::new("configuration-reset-profiles", ui::t("Reset"))
                        .tab_index(0_isize)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.comparison = Comparison::default();
                            this.compare(cx);
                        })),
                )
            })
            .when(
                self.search.active() && self.searching.is_none() && self.settings.is_some(),
                |column| {
                    column.child(
                        Button::new("configuration-clear", ui::t("Clear filters"))
                            .tab_index(0_isize)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.clear_search(window, cx);
                                this.refilter(false, cx);
                            })),
                    )
                },
            )
    }
}

impl Render for ConfigurationExplorer {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let compact = self.compact;
        let owner = cx.entity();
        let detail = if let Some(setting) = self.setting() {
            v_flex()
                .id("configuration-detail")
                .min_w_0()
                .min_h_0()
                .flex_1()
                .overflow_y_scroll()
                .track_scroll(&self.detail_scroll)
                .child(self.details(setting, cx))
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
            .key_context("SpringConfigurationExplorer")
            .capture_key_down(cx.listener(Self::key_down))
            .child(
                canvas(
                    move |bounds, window, cx| {
                        let narrow = bounds.size.width < rems(62.).to_pixels(window.rem_size());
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
                    .when(self.index.is_some() && !self.module.is_empty(), |body| {
                        body.child(self.sidebar(window, cx))
                    })
                    .child(detail),
            )
    }
}

impl Focusable for ConfigurationExplorer {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl EventEmitter<()> for ConfigurationExplorer {}

impl Item for ConfigurationExplorer {
    type Event = ();

    fn deactivated(&mut self, _: &mut Window, _: &mut Context<Self>) {
        self.navigation = None;
    }

    fn tab_content_text(&self, _: usize, _: &App) -> SharedString {
        ui::t("Spring Configuration").into()
    }

    fn tab_icon(&self, _: &Window, _: &App) -> Option<Icon> {
        Some(Icon::new(IconName::Settings))
    }

    fn show_toolbar(&self) -> bool {
        false
    }
}

#[cfg(any(test, feature = "test-support"))]
pub enum Drive {
    Module(String),
    Compare(String, String, String),
    Search(String),
    Filter(Filter),
    Select(String),
    Source(bool, usize),
    Binding(usize),
    Problem(usize),
    Synthetic(Arc<ConfigurationIndex>),
    Refresh,
}

#[cfg(any(test, feature = "test-support"))]
pub struct Snapshot {
    pub index: Arc<ConfigurationIndex>,
    pub module: String,
    pub before: String,
    pub after: String,
    pub environment: String,
    pub settings: Arc<Vec<Setting>>,
    pub selected: Option<usize>,
    pub matches: usize,
    pub visible: Vec<usize>,
}

#[cfg(any(test, feature = "test-support"))]
fn item(workspace: &Workspace, cx: &App) -> anyhow::Result<Entity<ConfigurationExplorer>> {
    use anyhow::Context as _;
    workspace
        .item_of_type::<ConfigurationExplorer>(cx)
        .context("Spring Configuration is not open")
}

#[cfg(any(test, feature = "test-support"))]
pub fn ready(workspace: &Workspace, cx: &App) -> anyhow::Result<Option<Snapshot>> {
    let item = item(workspace, cx)?;
    let this = item.read(cx);
    anyhow::ensure!(!this.open_failed, "Could not open Spring source");
    if this.loading.is_some()
        || this.comparing.is_some()
        || this.searching.is_some()
        || this.navigation.is_some()
        || !this.is_current(cx)
    {
        return Ok(None);
    }
    let (Some(index), Some(settings)) = (this.index.clone(), this.settings.clone()) else {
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
        module: this.module.clone(),
        before: this.comparison.before.clone(),
        after: this.comparison.after.clone(),
        environment: this.comparison.environment.clone(),
        settings,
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
                this.cursor = None;
                this.preferred = None;
                this.module.clear();
                this.explicit_module = None;
                this.comparison = Comparison::default();
                this.clear_search(window, cx);
                this.synthetic = true;
                this.state = State::Indexed(index.index.clone(), false);
                this.configuration_generation = Some(index.generation);
                this.set_index(index, cx);
            }
            Drive::Refresh => this.reload(cx),
            Drive::Module(module) => {
                ensure!(
                    this.index
                        .as_ref()
                        .is_some_and(|index| this.available_modules(index).contains(&module)),
                    "Unknown Spring configuration module"
                );
                this.change_module(module, cx);
            }
            Drive::Compare(before, after, environment) => {
                ensure!(!this.module.is_empty(), "Select an application module");
                ensure!(
                    environment.is_empty()
                        || environment.split(',').all(|name| {
                            valid_environment_name(name)
                                && this.settings.as_ref().is_some_and(|settings| {
                                    settings.iter().any(|setting| {
                                        setting.environment == name && !setting.sensitive()
                                    })
                                })
                        }),
                    "Invalid environment variable name"
                );
                ensure!(this.index.is_some(), "No Spring configuration index");
                this.comparison = Comparison {
                    before,
                    after,
                    environment,
                };
                this.compare(cx);
            }
            Drive::Search(query) => {
                this.search_field
                    .read(cx)
                    .editor()
                    .clone()
                    .set_text(&query, window, cx);
                this.search.query = query;
                this.refilter(false, cx);
            }
            Drive::Filter(filter) => {
                this.search.filter = filter;
                this.refilter(false, cx);
            }
            Drive::Select(key) => {
                ensure!(
                    this.is_current(cx),
                    "Spring configuration index has changed"
                );
                let settings = this
                    .settings
                    .as_ref()
                    .context("Missing Spring configuration settings")?;
                let row = this
                    .matches
                    .iter()
                    .position(|&id| settings.get(id).is_some_and(|setting| setting.key == key))
                    .context("Configuration key is not in the filtered list")?;
                this.select_row(row, cx);
            }
            command => {
                ensure!(
                    this.is_current(cx),
                    "Spring configuration index has changed"
                );
                ensure!(!this.synthetic, "Cannot open synthetic sources");
                let setting = this
                    .setting()
                    .context("No selected Spring configuration key")?;
                let location = match command {
                    Drive::Source(after, position) => {
                        let sources = if after {
                            &setting.after
                        } else {
                            &setting.before
                        };
                        sources
                            .get(position)
                            .and_then(|source| source.location.as_ref())
                            .context("Missing source location")?
                    }
                    Drive::Binding(position) => {
                        &setting
                            .bindings
                            .get(position)
                            .context("Missing binding")?
                            .location
                    }
                    Drive::Problem(position) => {
                        &setting
                            .problems
                            .get(position)
                            .context("Missing diagnostic")?
                            .location
                    }
                    _ => anyhow::bail!("Unknown Spring configuration command"),
                };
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
    use project::spring::configuration::Problem;

    async fn explorer(cx: &mut TestAppContext) -> EditorLspTestContext {
        cx.update(init);
        let java = Language::new(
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
        let mut cx = EditorLspTestContext::new(java, Default::default(), cx).await;
        cx.set_state("/*😀*/ class «ClientPropertiesˇ» {}");
        cx.run_until_parked();
        cx.dispatch_action(ShowSpringConfiguration);
        cx.run_until_parked();
        cx
    }

    fn snapshot(cx: &mut EditorLspTestContext) -> Snapshot {
        cx.update_workspace(|workspace, _, cx| ready(workspace, cx))
            .expect("no configuration error")
            .expect("ready configuration")
    }

    fn run(cx: &mut EditorLspTestContext, command: Drive) -> Snapshot {
        cx.update_workspace(|workspace, window, cx| drive(workspace, command, window, cx))
            .expect("configuration action");
        cx.run_until_parked();
        snapshot(cx)
    }

    fn selected(snapshot: &Snapshot) -> &Setting {
        snapshot
            .settings
            .get(snapshot.selected.expect("selected row"))
            .expect("setting")
    }

    fn from_source(cx: &mut EditorLspTestContext, location: Location) -> Snapshot {
        cx.update_workspace(|workspace, _, cx| {
            item(workspace, cx)
                .expect("explorer")
                .update(cx, |this, cx| {
                    this.cursor = Some(location);
                    this.compare(cx);
                });
        });
        cx.run_until_parked();
        snapshot(cx)
    }

    #[gpui::test]
    async fn configuration_reuses_tab_and_handles_navigation_errors(cx: &mut TestAppContext) {
        let mut cx = explorer(cx).await;
        let view = cx.update_workspace(|workspace, _, cx| {
            let view = item(workspace, cx).expect("open explorer");
            let state = view.read(cx);
            assert!(matches!(state.state, State::Message(_)));
            assert!(state.index.is_none());
            assert_eq!(
                state.cursor.as_ref().map(|source| source.range.start),
                Some(lsp::Position::new(
                    0,
                    "/*😀*/ class ".encode_utf16().count() as u32
                ))
            );
            view
        });
        cx.dispatch_action(ShowSpringConfiguration);
        cx.run_until_parked();
        cx.update_workspace(|workspace, window, cx| {
            assert_eq!(
                workspace.items_of_type::<ConfigurationExplorer>(cx).count(),
                1
            );
            assert_eq!(
                workspace.active_item_as::<ConfigurationExplorer>(cx),
                Some(view.clone())
            );
            view.update(cx, |this, cx| {
                this.navigate(Task::ready(Err(anyhow::anyhow!("unavailable"))), window, cx);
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
            let (_, source) = editor_source(workspace, cx).expect("active Java editor");
            assert_eq!(source.range.start, lsp::Position::new(0, 0));
            assert!(!view.read(cx).open_failed);
        });
    }

    #[gpui::test]
    async fn configuration_filters_large_indexes_and_preserves_the_key_across_profiles(
        cx: &mut TestAppContext,
    ) {
        let mut cx = explorer(cx).await;
        let all = run(
            &mut cx,
            Drive::Synthetic(ConfigurationIndex::synthetic(10_000)),
        );
        assert_eq!(all.matches, 10_000);
        assert_eq!(all.module, "application");
        cx.simulate_keystrokes("end");
        assert_eq!(snapshot(&mut cx).selected, all.visible.last().copied());
        cx.simulate_keystrokes("home down");
        assert_eq!(snapshot(&mut cx).selected, all.visible.get(1).copied());
        cx.simulate_keystrokes("/");
        cx.simulate_input("application sample.item-9876");
        cx.run_until_parked();
        let filtered = snapshot(&mut cx);
        assert_eq!(filtered.matches, 1);
        assert_eq!(selected(&filtered).key, "sample.item-9876");
        cx.simulate_keystrokes("escape escape");
        cx.run_until_parked();
        assert_eq!(snapshot(&mut cx).matches, 10_000);
        let compared = run(
            &mut cx,
            Drive::Compare("prod".into(), "dev".into(), String::new()),
        );
        assert_eq!(selected(&compared).key, "sample.item-9876");
        assert!(compared.visible.iter().take(5_000).all(|id| {
            compared
                .settings
                .get(*id)
                .is_some_and(|setting| setting.changed)
        }));
        let chosen = selected(&compared);
        assert_eq!(
            chosen.before.first().expect("default document").name,
            "application.yml"
        );
        assert_eq!(
            chosen.after.first().expect("profile override").name,
            "application-dev.yml"
        );
        assert_eq!(
            chosen.after.get(1).expect("base document").name,
            "application.yml"
        );
        let changed = run(&mut cx, Drive::Filter(Filter::Changed));
        assert_eq!(changed.matches, 5_000);
        assert!(changed.visible.iter().all(|id| {
            changed
                .settings
                .get(*id)
                .is_some_and(|setting| setting.changed)
        }));
        let none = run(&mut cx, Drive::Filter(Filter::Problems));
        assert_eq!(none.matches, 0);
        assert!(none.selected.is_none());
    }

    #[gpui::test]
    async fn configuration_resolves_exact_java_and_yaml_ranges_without_fallback(
        cx: &mut TestAppContext,
    ) {
        let mut cx = explorer(cx).await;
        run(&mut cx, Drive::Synthetic(ConfigurationIndex::synthetic(20)));
        let chosen = run(&mut cx, Drive::Select("sample.item-13".into()));
        let java = java_source(selected(&chosen)).expect("field").clone();
        let mut yaml = primary_source(selected(&chosen)).expect("property").clone();
        assert_eq!(java.range.start.line, 13);
        assert_eq!(yaml.range.start.line, 13);
        assert_eq!(selected(&from_source(&mut cx, java)).key, "sample.item-13");
        assert_eq!(
            selected(&from_source(&mut cx, yaml.clone())).key,
            "sample.item-13"
        );
        yaml.range.start = yaml.range.end;
        let missed = from_source(&mut cx, yaml);
        assert_eq!(missed.matches, 20);
        assert_eq!(missed.selected, None);
        cx.simulate_keystrokes("down");
        assert_eq!(snapshot(&mut cx).selected, Some(0));
    }

    #[gpui::test]
    async fn configuration_simulates_names_only_in_b_and_rejects_assignments(
        cx: &mut TestAppContext,
    ) {
        let mut cx = explorer(cx).await;
        run(&mut cx, Drive::Synthetic(ConfigurationIndex::synthetic(4)));
        run(&mut cx, Drive::Select("sample.item-3".into()));
        let compared = run(
            &mut cx,
            Drive::Compare(String::new(), "dev".into(), "SAMPLE_ITEM3".into()),
        );
        let setting = selected(&compared);
        let first = setting.after.first().expect("environment");
        assert_eq!(first.name, "SAMPLE_ITEM3");
        assert!(first.location.is_none());
        assert_eq!(setting.before.len(), 1);
        assert!(setting.before.first().expect("A source").location.is_some());
        assert!(setting.changed);
        cx.update_workspace(|workspace, window, cx| {
            for command in [
                Drive::Compare(String::new(), String::new(), "SAMPLE_ITEM3=value".into()),
                Drive::Compare(
                    String::new(),
                    String::new(),
                    "SAMPLE_ITEM3,invalid name".into(),
                ),
                Drive::Binding(0),
                Drive::Source(false, 0),
                Drive::Module("other".into()),
            ] {
                assert!(drive(workspace, command, window, cx).is_err());
            }
        });
        assert_eq!(snapshot(&mut cx).environment, "SAMPLE_ITEM3");
    }

    #[gpui::test]
    async fn configuration_discards_obsolete_searches_and_revoked_locations(
        cx: &mut TestAppContext,
    ) {
        let mut cx = explorer(cx).await;
        let fresh = ConfigurationIndex::synthetic(8);
        cx.update_workspace(|workspace, window, cx| {
            for command in [
                Drive::Synthetic(ConfigurationIndex::synthetic(1_000)),
                Drive::Compare(String::new(), "dev".into(), String::new()),
                Drive::Search("sample.item-999".into()),
                Drive::Synthetic(fresh.clone()),
                Drive::Search("sample.item-2".into()),
            ] {
                drive(workspace, command, window, cx).expect("update comparison");
            }
        });
        cx.run_until_parked();
        let filtered = snapshot(&mut cx);
        assert!(Arc::ptr_eq(&filtered.index, &fresh));
        assert_eq!(filtered.matches, 1);
        assert_eq!(selected(&filtered).key, "sample.item-2");
        assert!(!selected(&filtered).changed);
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
            assert!(this.index.is_none() && this.settings.is_none() && this.matches.is_empty());
            assert!(
                this.searching.is_none() && this.comparing.is_none() && this.navigation.is_none()
            );
            assert!(drive(workspace, Drive::Source(true, 0), window, cx).is_err());
        });
    }

    #[test]
    fn configuration_requires_an_explicit_choice_for_shared_application_sources() {
        let modules = [
            "application".to_owned(),
            "batch".to_owned(),
            "library".to_owned(),
        ];
        let shared = ["application".to_owned(), "batch".to_owned()];
        assert_eq!(
            selected_module(&modules, &shared, "application", None),
            None
        );
        assert_eq!(
            selected_module(&modules, &shared, "application", Some("library")),
            None
        );
        assert_eq!(
            selected_module(&modules, &shared, "application", Some("batch")).as_deref(),
            Some("batch")
        );
        assert_eq!(
            selected_module(
                &modules,
                &["batch".to_owned()],
                "application",
                Some("application")
            )
            .as_deref(),
            Some("batch")
        );
        assert_eq!(
            selected_module(&modules, &[], "", None).as_deref(),
            Some("application")
        );
    }

    #[test]
    fn configuration_disambiguates_equal_filenames_across_resource_roots() {
        let mut setting = ConfigurationIndex::synthetic(1)
            .compare("application", "", "", "")
            .expect("synthetic configuration")
            .pop()
            .expect("configured key");
        let directory = common_directory(&setting).expect("shared resource directory");
        assert!(directory.ends_with("src/main/resources"));
        let source = setting.after.first_mut().expect("B source");
        source.path_label = "application · src/main/resources/config/application.yml".into();
        assert_eq!(
            source_directory(source),
            Some("application · src/main/resources/config")
        );
        assert_eq!(common_directory(&setting), None);
    }

    #[test]
    fn configuration_hides_sensitive_defaults_descriptions_and_simulation_controls() {
        for key in [
            "spring.datasource.password",
            "sample.api-key",
            "sample.accessToken",
        ] {
            let setting = Setting {
                key: key.to_owned(),
                description: Some("placeholder".into()),
                default_value: Some("placeholder".into()),
                environment: "SAMPLE".into(),
                ..Default::default()
            };
            assert!(VisibleMetadata::for_setting(&setting).is_none());
        }
        let setting = Setting {
            key: "demo.client.retry-count".into(),
            description: Some("Maximum retries after the first request.".into()),
            default_value: Some("3".into()),
            environment: "DEMO_CLIENT_RETRYCOUNT".into(),
            ..Default::default()
        };
        let visible = VisibleMetadata::for_setting(&setting).expect("public property");
        assert_eq!(visible.description, setting.description.as_ref());
        assert_eq!(visible.default_value, setting.default_value.as_ref());
        assert_eq!(visible.environment, Some(&setting.environment));
    }

    #[test]
    fn configuration_lists_active_sources_and_bindings_before_inactive_keys() {
        let mut explicit = ConfigurationIndex::synthetic(1)
            .compare("application", "", "", "")
            .expect("synthetic configuration")
            .pop()
            .expect("configured key");
        explicit.bindings.clear();
        let location = Location {
            path: "ClientProperties.java".into(),
            range: Default::default(),
        };
        let settings = [
            Setting {
                key: "demo.inactive".into(),
                uncertain: true,
                ..Default::default()
            },
            Setting {
                key: "demo.metadata".into(),
                metadata: Some("library".into()),
                ..Default::default()
            },
            explicit,
            Setting {
                key: "demo.java".into(),
                bindings: vec![project::spring::configuration::Binding {
                    kind: BindingKind::Field,
                    ty: None,
                    location,
                }],
                ..Default::default()
            },
        ];
        assert_eq!(
            Search::default().run(&settings, "app", None, false).0,
            [2, 3, 0, 1]
        );
    }

    #[test]
    fn configuration_preserves_ambiguous_cursor_when_refreshing_comparisons() {
        let settings = ["sample.url", "sample.port"].map(|key| Setting {
            key: key.to_owned(),
            ..Default::default()
        });
        let mut search = Search {
            scope: Some(Arc::new(
                settings.iter().map(|setting| setting.key.clone()).collect(),
            )),
            ..Default::default()
        };
        assert_eq!(search.run(&settings, "app", None, true).1, None);
        assert_eq!(search.run(&settings, "app", None, false).1, None);
        assert_eq!(
            search.run(&settings, "app", Some("sample.port"), false).1,
            Some(1)
        );
        search.query = "port".into();
        assert_eq!(
            search.run(&settings, "app", None, false),
            (vec![1], Some(0))
        );
    }

    #[test]
    fn configuration_keeps_profile_order_and_scopes_ambiguous_bindings() {
        let mut names = String::new();
        for profile in ["prod", "dev", "prod", "prod"] {
            toggle_name(&mut names, profile);
        }
        assert_eq!(names, "dev,prod");
        toggle_name(&mut names, "");
        assert!(names.is_empty());

        let source = Location {
            path: "application.yaml".into(),
            range: Default::default(),
        };
        let setting = |key: &str, kind| Setting {
            key: key.into(),
            problems: vec![Problem {
                kind,
                location: source.clone(),
            }],
            ..Default::default()
        };
        let settings = [
            Setting {
                key: "metadata".into(),
                metadata: Some("library".into()),
                ..Default::default()
            },
            setting("sample.url", IssueKind::Unknown),
            setting("sample.url-name", IssueKind::Duplicate),
            setting("sample.port", IssueKind::Conflict),
            Setting {
                key: "extra".into(),
                uncertain: true,
                ..Default::default()
            },
        ];
        let mut search = Search::default();
        assert_eq!(search.run(&settings, "app", None, false).0, [1, 2, 3, 4, 0]);
        for (filter, expected) in [
            (Filter::Unknown, 1),
            (Filter::Duplicate, 2),
            (Filter::Conflict, 3),
            (Filter::Uncertain, 4),
            (Filter::Metadata, 0),
        ] {
            search.filter = filter;
            assert_eq!(search.run(&settings, "app", None, false).0, [expected]);
        }
        let search = Search {
            scope: Some(Arc::new(BTreeSet::from([
                "sample.url".to_owned(),
                "sample.port".to_owned(),
            ]))),
            ..Default::default()
        };
        let (matches, selected) = search.run(&settings, "app", None, true);
        assert_eq!(matches, [1, 3]);
        assert!(selected.is_none());
    }
}
