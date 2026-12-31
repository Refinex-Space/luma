pub mod bean_explorer;
pub mod configuration_explorer;
pub mod endpoint_explorer;
pub mod microservices;
pub mod related;

use std::{any::TypeId, collections::BTreeSet, path::PathBuf, sync::Arc};

use editor::{
    Editor, SelectionEffects,
    actions::{FindSpringInjections, GoToSpringBean, SelectSpringLanguageServer, ShowSpringBeans},
    scroll::Autoscroll,
};
use fuzzy::StringMatchCandidate;
use gpui::{BackgroundExecutor, DismissEvent, DispatchPhase, Entity, Task, WeakEntity};
use language::{BufferEvent, LocalFile as _, ToPointUtf16, point_to_lsp};
use picker::{Picker, PickerDelegate};
use project::{
    Event, File, Project, WorktreeId,
    java_project::JavaImportStatus,
    spring::{
        SpringMainClass, SpringModule, SpringStatus,
        beans::{Bean, BeanIndex, Injection, Location},
    },
    trusted_worktrees::{TrustedWorktrees, TrustedWorktreesEvent},
};
use text::OffsetRangeExt as _;
use ui::{ListItem, ListItemSpacing, Tooltip, prelude::*};
use util::{ResultExt as _, rel_path::RelPath};
use workspace::{OpenProjectStructure, Workspace};

pub(super) fn init(cx: &mut App) {
    bean_explorer::init(cx);
    configuration_explorer::init(cx);
    endpoint_explorer::init(cx);
    microservices::init(cx);
    cx.observe_new(register_editor).detach();
    cx.observe_new(|workspace: &mut Workspace, _, _| {
        workspace.register_action(|workspace, _: &ShowSpringBeans, window, cx| {
            let project = workspace.project().read(cx);
            let path = workspace
                .active_item(cx)
                .and_then(|item| item.project_path(cx));
            let tree = path.as_ref().map(|path| path.worktree_id).or_else(|| {
                let mut trees = project.visible_worktrees(cx);
                let tree = trees.next()?.read(cx).id();
                trees.next().is_none().then_some(tree)
            });
            let path = path.and_then(|path| project.absolute_path(&path, cx));
            show(
                workspace,
                tree.map(|tree| Source {
                    tree,
                    path,
                    cursor: None,
                }),
                Query::All,
                window,
                cx,
            );
        });
    })
    .detach();
}

fn editor_source(workspace: &Workspace, cx: &App) -> Option<(WorktreeId, Location)> {
    let editor = workspace.active_item_as::<Editor>(cx)?;
    let editor = editor.read(cx);
    // After a source jump the selection head can be outside the half-open symbol range.
    let (buffer, anchor) = editor
        .buffer()
        .read(cx)
        .text_anchor_for_position(editor.selections.newest_anchor().start, cx)?;
    let buffer = buffer.read(cx);
    let file = File::from_dyn(buffer.file())?;
    if !file.is_local || file.is_private {
        return None;
    }
    let position = point_to_lsp(anchor.to_point_utf16(buffer));
    Some((
        file.worktree_id(cx),
        Location {
            path: file.abs_path(cx),
            range: lsp::Range::new(position, position),
        },
    ))
}

fn navigate(
    workspace: Entity<Workspace>,
    location: project::Location,
    secondary: bool,
    window: &mut Window,
    cx: &mut App,
) {
    let range = location.range.to_point(location.buffer.read(cx));
    let editor = workspace.update(cx, |workspace, cx| {
        let pane = secondary.then(|| workspace.adjacent_pane(window, cx));
        workspace.open_project_item::<Editor>(
            pane,
            location.buffer,
            true,
            true,
            true,
            true,
            window,
            cx,
        )
    });
    editor.update(cx, |editor, cx| {
        editor.change_selections(
            SelectionEffects::scroll(Autoscroll::center()),
            window,
            cx,
            |selections| selections.select_ranges([range]),
        );
    });
}

fn register_editor(editor: &mut Editor, _: Option<&mut Window>, _: &mut Context<Editor>) {
    if !editor.mode().is_full() {
        return;
    }
    related::register(editor);
    editor
        .register_action_renderer(|editor, window, cx| {
            if !editor.lsp_data_enabled()
                || !editor
                    .language_at(editor.selections.newest_anchor().head(), cx)
                    .is_some_and(|language| language.name() == "Java")
            {
                return;
            }
            for (action, query) in [
                (TypeId::of::<GoToSpringBean>(), Query::Definitions),
                (TypeId::of::<FindSpringInjections>(), Query::Injections),
            ] {
                let editor = cx.weak_entity();
                window.on_action(action, move |_, phase, window, cx| {
                    if phase != DispatchPhase::Bubble {
                        return;
                    }
                    let Some(editor) = editor.upgrade() else {
                        return;
                    };
                    let editor = editor.read(cx);
                    let Some(workspace) = editor.workspace() else {
                        return;
                    };
                    // A jump selects the whole symbol. Its head may be past the half-open range.
                    let source = editor
                        .buffer()
                        .read(cx)
                        .text_anchor_for_position(editor.selections.newest_anchor().start, cx);
                    let source = source.and_then(|(buffer, anchor)| {
                        let document = buffer.read(cx);
                        let file = File::from_dyn(document.file())?;
                        if !file.is_local || file.is_private {
                            return None;
                        }
                        let position = point_to_lsp(anchor.to_point_utf16(document));
                        Some(Source {
                            tree: file.worktree_id(cx),
                            path: Some(file.abs_path(cx)),
                            cursor: Some((buffer, position)),
                        })
                    });
                    workspace.update(cx, |workspace, cx| {
                        show(workspace, source, query, window, cx);
                    });
                });
            }
        })
        .detach();
}

struct Source {
    tree: WorktreeId,
    path: Option<PathBuf>,
    cursor: Option<(Entity<language::Buffer>, lsp::Position)>,
}

#[derive(Clone, Copy)]
enum Query {
    All,
    Definitions,
    Injections,
}

fn show(
    workspace: &mut Workspace,
    source: Option<Source>,
    query: Query,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let project = workspace.project().clone();
    let handle = cx.weak_entity();
    let tree = source.as_ref().map(|source| source.tree);
    workspace.toggle_modal(
        window,
        cx,
        |window, cx: &mut Context<Picker<SpringPicker>>| {
            cx.observe_in(&project, window, |picker, _, window, cx| {
                if picker.delegate.sync(cx) {
                    picker.refresh(window, cx);
                }
            })
            .detach();
            cx.subscribe_in(
                &project,
                window,
                move |picker, _, event, window, cx| match event {
                    Event::WorktreeRemoved(id) if Some(*id) == tree => {
                        picker.delegate.invalidate(cx)
                    }
                    Event::Closed | Event::RemoteIdChanged(_) => picker.delegate.invalidate(cx),
                    Event::BufferEdited { .. } if picker.delegate.sync(cx) => {
                        picker.refresh(window, cx)
                    }
                    _ => {}
                },
            )
            .detach();
            if let Some((buffer, _)) = source.as_ref().and_then(|source| source.cursor.as_ref()) {
                cx.subscribe(buffer, |picker, _, event, cx| {
                    if matches!(
                        event,
                        BufferEvent::Edited { .. }
                            | BufferEvent::Reloaded
                            | BufferEvent::FileHandleChanged
                            | BufferEvent::LanguageChanged(_)
                    ) {
                        picker.delegate.invalidate(cx);
                    }
                })
                .detach();
            }
            if let Some(trust) = TrustedWorktrees::try_get_global(cx) {
                let store = project.read(cx).worktree_store().downgrade();
                cx.subscribe(&trust, move |picker, _, event, cx| {
                    if let TrustedWorktreesEvent::Restricted(changed, _) = event
                        && *changed == store
                    {
                        picker.delegate.invalidate(cx);
                    }
                })
                .detach();
            }
            let state = State::read(project.read(cx), tree, cx);
            let delegate = SpringPicker {
                workspace: handle,
                project,
                tree,
                source,
                query,
                state,
                results: None,
                matches: Vec::new(),
                selected: 0,
                navigation: None,
                open_failed: false,
            };
            let width = rems(44.)
                .to_pixels(window.rem_size())
                .min(window.viewport_size().width * 0.9);
            Picker::uniform_list(delegate, window, cx)
                .initial_width(Rems::from_pixels(width, window))
                .max_height(Rems::from_pixels(
                    window.viewport_size().height * 0.7,
                    window,
                ))
                .show_scrollbar(true)
                .reopenable(false, cx)
        },
    );
}

enum State {
    Message(&'static str),
    Setup(SetupIssue),
    Stale,
    Indexed(Arc<BeanIndex>, bool),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SetupIssue {
    ImportFailed,
    MissingTools,
    ToolsFailed,
}

impl SetupIssue {
    fn message(self) -> &'static str {
        match self {
            Self::ImportFailed => ui::t("Java project import failed"),
            Self::MissingTools => ui::t("Choose a trusted Spring Tools JAR outside the workspace."),
            Self::ToolsFailed => {
                ui::t("Spring Tools failed. Check the JAR or review the JDK in Project Structure.")
            }
        }
    }

    fn actions(self) -> &'static [SetupAction] {
        use SetupAction::{ProjectStructure, RestartTools, SelectJar};
        match self {
            Self::ImportFailed => &[ProjectStructure],
            Self::MissingTools => &[SelectJar],
            Self::ToolsFailed => &[RestartTools, SelectJar, ProjectStructure],
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SetupAction {
    SelectJar,
    RestartTools,
    ProjectStructure,
}

impl SetupAction {
    fn run(self, project: &Entity<Project>, tree: WorktreeId, window: &mut Window, cx: &mut App) {
        let owner = project.read(cx);
        if !State::read(owner, Some(tree), cx).allows(self)
            || TrustedWorktrees::try_get_global(cx)
                .and_then(|trust| {
                    trust
                        .read(cx)
                        .worktree_trust_version(&owner.worktree_store(), tree, cx)
                })
                .is_none()
        {
            return;
        }
        match self {
            Self::SelectJar => window.dispatch_action(Box::new(SelectSpringLanguageServer), cx),
            // The active editor may belong to another root when a picker or explorer has focus.
            Self::RestartTools => {
                project.update(cx, |project, cx| project.restart_spring_tools(tree, cx));
            }
            Self::ProjectStructure => window.dispatch_action(
                Box::new(OpenProjectStructure {
                    target: Some((tree, RelPath::empty_arc()).into()),
                    ..Default::default()
                }),
                cx,
            ),
        }
    }

    fn caption(self) -> (&'static str, &'static str) {
        match self {
            Self::SelectJar => ("select-spring-tools", ui::t("Select Spring Tools JAR")),
            Self::RestartTools => ("retry-spring-tools", ui::t("Restart service")),
            Self::ProjectStructure => ("spring-project-structure", ui::t("Project Structure…")),
        }
    }

    fn button(self, project: &Entity<Project>, tree: WorktreeId) -> Button {
        let project = project.clone();
        let (id, label) = self.caption();
        Button::new(id, label)
            .tab_index(0_isize)
            .on_click(move |_, window, cx| self.run(&project, tree, window, cx))
    }
}

impl State {
    fn read(project: &Project, tree: Option<WorktreeId>, cx: &App) -> Self {
        let unavailable = Self::Message(ui::t("Open a trusted local Java project with JDT LS"));
        let Some(tree) = tree.filter(|_| project.is_local() && !project.is_shared()) else {
            return unavailable;
        };
        let importing = Self::Message(ui::t("Importing Java project…"));
        match project.java_project(tree).map(|state| state.status()) {
            Some(JavaImportStatus::Loading) => return importing,
            Some(JavaImportStatus::AwaitingBuildSync) => {
                return Self::Message(ui::t("Waiting for Java build synchronization…"));
            }
            Some(JavaImportStatus::Failed(_)) => return Self::Setup(SetupIssue::ImportFailed),
            Some(JavaImportStatus::Ready) => {}
            _ => return unavailable,
        }
        let Some(spring) = project.spring_project(tree) else {
            return unavailable;
        };
        let indexing = Self::Message(ui::t("Indexing Spring beans…"));
        match spring.status {
            SpringStatus::Importing => importing,
            SpringStatus::NoSpring => Self::Message(ui::t("No Spring modules detected")),
            SpringStatus::NotConfigured => Self::Setup(SetupIssue::MissingTools),
            SpringStatus::Starting => Self::Message(ui::t("Starting Spring Tools…")),
            SpringStatus::Indexing => indexing,
            SpringStatus::Failed(_) => Self::Setup(SetupIssue::ToolsFailed),
            SpringStatus::Ready | SpringStatus::Incomplete => {
                if spring.has_unsaved_changes(cx) {
                    return Self::Message(ui::t("Save your changes to use Spring navigation"));
                }
                match &spring.index {
                    Some(index) if index.revision == spring.revision => {
                        Self::Indexed(index.clone(), spring.status == SpringStatus::Incomplete)
                    }
                    _ => indexing,
                }
            }
        }
    }

    fn matches(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Indexed(left, partial), Self::Indexed(right, other_partial)) => {
                Arc::ptr_eq(left, right) && partial == other_partial
            }
            (Self::Message(left), Self::Message(right)) => left == right,
            (Self::Setup(left), Self::Setup(right)) => left == right,
            _ => false,
        }
    }

    fn allows(&self, action: SetupAction) -> bool {
        match self {
            Self::Setup(issue) => issue.actions().contains(&action),
            Self::Indexed(_, true) => action == SetupAction::RestartTools,
            _ => false,
        }
    }

    fn setup_controls(&self, project: &Entity<Project>, tree: Option<WorktreeId>) -> Option<Div> {
        let Self::Setup(issue) = self else {
            return None;
        };
        let tree = tree?;
        Some(
            h_flex()
                .min_w_0()
                .max_w_full()
                .flex_wrap()
                .justify_center()
                .gap_1()
                .children(issue.actions().iter().enumerate().map(|(index, action)| {
                    action
                        .button(project, tree)
                        .when(index == 0, |button| button.style(ButtonStyle::Outlined))
                })),
        )
    }
}

struct SpringPicker {
    workspace: WeakEntity<Workspace>,
    project: Entity<Project>,
    tree: Option<WorktreeId>,
    source: Option<Source>,
    query: Query,
    state: State,
    results: Option<Arc<Results>>,
    matches: Vec<usize>,
    selected: usize,
    navigation: Option<Task<()>>,
    open_failed: bool,
}

impl SpringPicker {
    fn invalidate(&mut self, cx: &mut Context<Picker<Self>>) {
        self.state = State::Stale;
        self.results = None;
        self.navigation = None;
        self.matches.clear();
        self.selected = 0;
        self.open_failed = false;
        cx.notify();
    }

    fn sync(&mut self, cx: &mut Context<Picker<Self>>) -> bool {
        if matches!(self.state, State::Stale) {
            return false;
        }
        let state = State::read(self.project.read(cx), self.tree, cx);
        if self.state.matches(&state) {
            return false;
        }
        self.invalidate(cx);
        self.state = state;
        true
    }

    fn item(&self, index: usize) -> Option<&Row> {
        self.results.as_ref()?.rows.get(*self.matches.get(index)?)
    }

    fn module(&self, cx: &App) -> Option<String> {
        if matches!(
            self.state,
            State::Stale | State::Message(_) | State::Setup(SetupIssue::ImportFailed)
        ) {
            return None;
        }
        let spring = self.project.read(cx).spring_project(self.tree?)?;
        let selected = self.item(self.selected);
        let module = selected
            .and_then(|item| {
                spring
                    .modules
                    .values()
                    .find(|module| module.name == item.module)
            })
            .or_else(|| spring.module(self.source.as_ref()?.path.as_deref()?))
            .or_else(|| spring.modules.values().next())?;
        Some(module_label(module))
    }
}

fn module_label(module: &SpringModule) -> String {
    let mut facts = vec![module.name.clone()];
    if module.boot {
        facts.push(format!(
            "Spring Boot {}",
            module.boot_version.as_deref().unwrap_or(ui::t("Unknown"))
        ));
    }
    if module.framework {
        facts.push(format!(
            "Spring Framework {}",
            module
                .framework_version
                .as_deref()
                .unwrap_or(ui::t("Unknown"))
        ));
    }
    facts.join("  ·  ")
}

struct Row {
    name: String,
    ty: String,
    module: String,
    description: String,
    location: Location,
    icon: IconName,
}

impl Row {
    fn main_class(main: &SpringMainClass) -> Self {
        Self {
            name: format!("{}.main()", main.ty.rsplit('.').next().unwrap_or(&main.ty)),
            ty: main.ty.clone(),
            module: main.module.clone(),
            description: ui::t("Main class").to_owned(),
            location: main.location.clone(),
            icon: IconName::FileCode,
        }
    }

    fn symbol(bean: &Bean, injection: Option<&Injection>) -> Self {
        let mut facts = Vec::new();
        let (name, ty, location, qualifiers, annotations, icon) = if let Some(point) = injection {
            (
                format!("{}.{}", bean.name, point.name),
                &point.ty,
                &point.location,
                &point.qualifiers,
                &point.annotations,
                IconName::ArrowRight,
            )
        } else {
            if bean.factory {
                facts.push("@Bean".to_owned());
            }
            if bean.primary {
                facts.push("@Primary".to_owned());
            }
            (
                bean.name.clone(),
                &bean.ty,
                &bean.location,
                &bean.qualifiers,
                &bean.annotations,
                if bean.factory {
                    IconName::Code
                } else {
                    IconName::Box
                },
            )
        };
        if !qualifiers.is_empty() {
            facts.push(format!("@Qualifier({})", qualifiers.join(", ")));
        }
        if !bean.profiles.is_empty() {
            facts.push(format!("@Profile({})", bean.profiles.join(", ")));
        }
        if bean.conditional {
            facts.push(ui::t("Conditional bean").to_owned());
        }
        if bean.test {
            facts.push(ui::t("Test sources").to_owned());
        }
        for annotation in annotations.iter().filter(|annotation| !annotation.meta) {
            let Some(name) = annotation.ty.rsplit('.').next() else {
                continue;
            };
            if !matches!(name, "" | "Bean" | "Primary" | "Qualifier" | "Profile") {
                facts.push(format!("@{name}"));
            }
        }
        if injection.is_none() && !bean.aliases.is_empty() {
            facts.push(format!("{} {}", ui::t("Alias"), bean.aliases.join(", ")));
        }
        Self {
            name,
            ty: ty.clone(),
            module: bean.module.clone(),
            description: facts.join("  ·  ").replace(['\r', '\n', '\t'], " "),
            location: location.clone(),
            icon,
        }
    }

    fn file(&self) -> String {
        let path = &self.location.path;
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        let line = self.location.range.start.line.saturating_add(1);
        format!("{name}:{line}")
    }
}

struct Results {
    rows: Vec<Row>,
    candidates: Vec<StringMatchCandidate>,
    empty: &'static str,
}

impl Results {
    fn build(
        index: &BeanIndex,
        mains: &[SpringMainClass],
        query: Query,
        cursor: Option<(PathBuf, lsp::Position)>,
    ) -> Self {
        let mut rows = Vec::new();
        let empty = match (query, cursor) {
            (Query::All, _) => {
                rows.extend(mains.iter().map(Row::main_class));
                rows.extend(index.beans.iter().map(|bean| Row::symbol(bean, None)));
                ui::t("No Spring beans found")
            }
            (Query::Definitions, Some((path, position))) => {
                let points = index.injections_at(&path, position);
                let mut seen = BTreeSet::new();
                for (_, point) in &points {
                    for bean in index.candidates(point) {
                        if seen.insert((&bean.location.path, bean.location.range.start, &bean.name))
                        {
                            rows.push(Row::symbol(bean, None));
                        }
                    }
                }
                if points.is_empty() {
                    ui::t("No injection point under the cursor")
                } else {
                    ui::t("No candidate Spring beans found")
                }
            }
            (Query::Injections, Some((path, position))) => {
                let beans = index.beans_at(&path, position);
                let mut seen = BTreeSet::new();
                for bean in &beans {
                    for (owner, point) in index.usages(bean) {
                        if seen.insert((
                            &point.location.path,
                            point.location.range.start,
                            &point.name,
                        )) {
                            rows.push(Row::symbol(owner, Some(point)));
                        }
                    }
                }
                if beans.is_empty() {
                    ui::t("No Spring bean under the cursor")
                } else {
                    ui::t("No injection points found")
                }
            }
            _ => ui::t("Spring results are out of date"),
        };
        let candidates = rows
            .iter()
            .enumerate()
            .map(|(index, row)| {
                StringMatchCandidate::new(
                    index,
                    &format!(
                        "{} {} {} {} {}",
                        row.name,
                        row.ty,
                        row.module,
                        row.description,
                        row.file()
                    ),
                )
            })
            .collect();
        Self {
            rows,
            candidates,
            empty,
        }
    }

    async fn filter(&self, query: Query, filter: &str, executor: BackgroundExecutor) -> Vec<usize> {
        if filter.is_empty() {
            return (0..self.rows.len()).collect();
        }
        let mut matches = fuzzy::match_strings(
            &self.candidates,
            filter,
            false,
            true,
            self.rows.len(),
            &Default::default(),
            executor,
        )
        .await
        .into_iter()
        .map(|item| item.candidate_id)
        .collect::<Vec<_>>();
        // Keep the index's @Primary ordering even after filtering candidates.
        if matches!(query, Query::Definitions) {
            matches.sort_unstable();
        }
        matches
    }
}

impl PickerDelegate for SpringPicker {
    type ListItem = ListItem;

    fn name() -> &'static str {
        "spring beans"
    }

    fn placeholder_text(&self, _: &mut Window, _: &mut App) -> Arc<str> {
        match self.query {
            Query::All => ui::t("Search Spring beans and main classes…"),
            Query::Definitions => ui::t("Search candidate Spring beans…"),
            Query::Injections => ui::t("Search Spring injection points…"),
        }
        .into()
    }

    fn match_count(&self) -> usize {
        self.matches.len()
    }

    fn selected_index(&self) -> usize {
        self.selected
    }

    fn set_selected_index(&mut self, index: usize, _: &mut Window, _: &mut Context<Picker<Self>>) {
        self.selected = index.min(self.match_count().saturating_sub(1));
    }

    fn no_matches_text(&self, _: &mut Window, _: &mut App) -> Option<SharedString> {
        let message = match &self.state {
            State::Message(message) => *message,
            State::Setup(issue) => issue.message(),
            State::Stale => ui::t("Spring results are out of date"),
            State::Indexed(..) => match &self.results {
                None => ui::t("Searching…"),
                Some(results) if results.rows.is_empty() => results.empty,
                Some(_) => ui::t("No matches"),
            },
        };
        Some(message.into())
    }

    fn update_matches(
        &mut self,
        filter: String,
        _: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Task<()> {
        let State::Indexed(index, _) = &self.state else {
            return Task::ready(());
        };
        let index = index.clone();
        let query = self.query;
        let results = match &self.results {
            Some(results) => Task::ready(results.clone()),
            None => {
                let Some(spring) = self
                    .tree
                    .and_then(|tree| self.project.read(cx).spring_project(tree))
                else {
                    self.invalidate(cx);
                    return Task::ready(());
                };
                let mains = spring.main_classes.clone();
                let cursor = self
                    .source
                    .as_ref()
                    .and_then(|source| Some((source.path.clone()?, source.cursor.as_ref()?.1)));
                let index = index.clone();
                cx.background_spawn(async move {
                    Arc::new(Results::build(&index, &mains, query, cursor))
                })
            }
        };
        cx.spawn(async move |picker, cx| {
            let results = results.await;
            let filter = filter.trim();
            let matches = results
                .filter(query, filter, cx.background_executor().clone())
                .await;
            picker
                .update(cx, |picker, cx| {
                    let delegate = &mut picker.delegate;
                    if let State::Indexed(current, _) = &delegate.state
                        && Arc::ptr_eq(current, &index)
                    {
                        delegate.results = Some(results);
                        delegate.matches = matches;
                        delegate.selected = 0;
                        cx.notify();
                    }
                })
                .log_err();
        })
    }

    fn confirm(&mut self, secondary: bool, window: &mut Window, cx: &mut Context<Picker<Self>>) {
        if self.navigation.is_some() {
            return;
        }
        if let (Some(tree), State::Setup(issue)) = (self.tree, &self.state)
            && let Some(action) = issue.actions().first()
        {
            return action.run(&self.project, tree, window, cx);
        }
        let (Some(tree), State::Indexed(index, _), Some(row)) =
            (self.tree, &self.state, self.item(self.selected))
        else {
            return;
        };
        if !self
            .state
            .matches(&State::read(self.project.read(cx), self.tree, cx))
        {
            self.invalidate(cx);
            return;
        }
        let task = self.project.update(cx, |project, cx| {
            project.open_spring_location(tree, index.revision, index, row.location.clone(), cx)
        });
        self.open_failed = false;
        self.navigation = Some(cx.spawn_in(window, async move |picker, cx| {
            let result = task.await;
            picker
                .update_in(cx, |picker, window, cx| {
                    let delegate = &mut picker.delegate;
                    delegate.navigation = None;
                    if !delegate.state.matches(&State::read(
                        delegate.project.read(cx),
                        delegate.tree,
                        cx,
                    )) {
                        delegate.invalidate(cx);
                        return;
                    }
                    let (Ok(location), Some(workspace)) = (result, delegate.workspace.upgrade())
                    else {
                        delegate.open_failed = true;
                        cx.notify();
                        return;
                    };
                    if let Some(editor) = workspace.read(cx).active_item_as::<Editor>(cx) {
                        editor
                            .update(cx, |editor, cx| {
                                editor.open_location(location, secondary, window, cx)
                            })
                            .detach_and_log_err(cx);
                    } else {
                        navigate(workspace, location, secondary, window, cx);
                    }
                    cx.emit(DismissEvent);
                })
                .log_err();
        }));
        cx.notify();
    }

    fn dismissed(&mut self, _: &mut Window, _: &mut Context<Picker<Self>>) {
        self.navigation = None;
    }

    fn render_match(
        &self,
        index: usize,
        selected: bool,
        _: &mut Window,
        _: &mut Context<Picker<Self>>,
    ) -> Option<ListItem> {
        let item = self.item(index)?;
        let file = item.file();
        let detail = if item.description.is_empty() {
            file
        } else {
            format!("{}  ·  {file}", item.description)
        };
        let label = format!(
            "{}  ·  {}  ·  {}\n{detail}",
            item.name, item.ty, item.module
        );
        Some(
            ListItem::new(index)
                .inset(true)
                .spacing(ListItemSpacing::Sparse)
                .toggle_state(selected)
                .aria_role(gpui::Role::Button)
                .aria_label(label.clone())
                .when(selected, |row| row.aria_active_descendant())
                .tooltip(Tooltip::text(label))
                .start_slot(
                    Icon::new(item.icon)
                        .size(IconSize::Small)
                        .color(Color::Muted),
                )
                .child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .overflow_hidden()
                        .child(
                            h_flex()
                                .gap_2()
                                .min_w_0()
                                .overflow_x_hidden()
                                .child(
                                    div()
                                        .max_w(gpui::relative(0.65))
                                        .flex_shrink_0()
                                        .overflow_hidden()
                                        .child(Label::new(item.name.clone()).truncate()),
                                )
                                .child(
                                    Label::new(item.ty.clone())
                                        .color(Color::Muted)
                                        .truncate_start(),
                                ),
                        )
                        .child(
                            Label::new(detail)
                                .size(LabelSize::Small)
                                .color(Color::Muted)
                                .truncate(),
                        ),
                )
                .end_slot(
                    Label::new(item.module.clone())
                        .size(LabelSize::Small)
                        .color(Color::Accent)
                        .truncate(),
                ),
        )
    }

    fn searchbar_trailer(
        &self,
        _: &mut Window,
        _: &mut Context<Picker<Self>>,
    ) -> Option<AnyElement> {
        let results = self.results.as_ref()?;
        let count = format!("{}/{}", self.match_count(), results.rows.len());
        Some(
            Label::new(format!("{}  {count}", ui::t("Static candidates")))
                .size(LabelSize::Small)
                .color(Color::Muted)
                .into_any_element(),
        )
    }

    fn render_footer(&self, _: &mut Window, cx: &mut Context<Picker<Self>>) -> Option<AnyElement> {
        let module = self.module(cx);
        let controls = self.state.setup_controls(&self.project, self.tree);
        let partial = matches!(self.state, State::Indexed(_, true));
        if module.is_none()
            && controls.is_none()
            && !partial
            && !self.open_failed
            && self.navigation.is_none()
        {
            return None;
        }
        Some(
            h_flex()
                .w_full()
                .min_w_0()
                .flex_wrap()
                .gap_2()
                .py_1p5()
                .px_2p5()
                .border_t_1()
                .border_color(cx.theme().colors().border_variant)
                .child(div().flex_1().min_w_0().when_some(module, |row, module| {
                    row.child(
                        Label::new(module)
                            .size(LabelSize::Small)
                            .color(Color::Muted)
                            .truncate(),
                    )
                }))
                .when(self.navigation.is_some(), |row| {
                    row.child(
                        Label::new(ui::t("Opening Spring source…"))
                            .color(Color::Muted)
                            .size(LabelSize::Small),
                    )
                })
                .when(self.open_failed, |row| {
                    row.child(
                        Label::new(ui::t("Could not open Spring source"))
                            .color(Color::Error)
                            .size(LabelSize::Small),
                    )
                })
                .when(partial, |row| {
                    row.child(
                        Label::new(ui::t("Partial Spring index"))
                            .color(Color::Warning)
                            .size(LabelSize::Small),
                    )
                    .when_some(self.tree, |row, tree| {
                        row.child(SetupAction::RestartTools.button(&self.project, tree))
                    })
                })
                .children(controls)
                .into_any_element(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use editor::test::editor_lsp_test_context::EditorLspTestContext;
    use gpui::TestAppContext;
    use language::{Language, LanguageConfig, LanguageMatcher};

    #[test]
    fn spring_setup_offers_recovery_for_the_affected_service() {
        use SetupAction::{ProjectStructure, RestartTools, SelectJar};

        assert_eq!(SetupIssue::MissingTools.actions(), &[SelectJar]);
        assert_eq!(
            SetupIssue::ToolsFailed.actions(),
            &[RestartTools, SelectJar, ProjectStructure]
        );
        assert_eq!(SetupIssue::ImportFailed.actions(), &[ProjectStructure]);
        assert!(
            !State::Setup(SetupIssue::ImportFailed).matches(&State::Setup(SetupIssue::ToolsFailed))
        );
    }

    #[test]
    fn spring_setup_revalidates_recovery_after_an_index_change() {
        let index = Arc::new(BeanIndex::default());
        assert!(State::Indexed(index.clone(), true).allows(SetupAction::RestartTools));
        for state in [
            State::Indexed(index, false),
            State::Message(ui::t("Starting Spring Tools…")),
            State::Stale,
        ] {
            for action in SetupIssue::ToolsFailed.actions() {
                assert!(!state.allows(*action));
            }
        }
        assert!(!State::Setup(SetupIssue::ImportFailed).allows(SetupAction::RestartTools));
    }

    #[gpui::test]
    async fn spring_picker_uses_selection_start_and_rejects_edits(cx: &mut TestAppContext) {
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
        let prefix = "/*😀*/ class ";
        cx.set_state(&format!("{prefix}«Exampleˇ» {{}}"));
        cx.run_until_parked();
        cx.dispatch_action(FindSpringInjections);
        cx.run_until_parked();
        let picker = cx.update_workspace(|workspace, _, cx| {
            workspace
                .active_modal::<Picker<SpringPicker>>(cx)
                .expect("Spring picker")
        });
        cx.update(|_, cx| {
            let delegate = &picker.read(cx).delegate;
            assert!(matches!(delegate.query, Query::Injections));
            assert!(matches!(delegate.state, State::Message(_)));
            let cursor = delegate
                .source
                .as_ref()
                .and_then(|source| source.cursor.as_ref());
            assert_eq!(
                cursor.map(|(_, position)| *position),
                Some(lsp::Position::new(0, prefix.encode_utf16().count() as u32))
            );
        });
        cx.set_state("class Changedˇ {}");
        cx.run_until_parked();
        cx.update(|_, cx| {
            let delegate = &picker.read(cx).delegate;
            assert!(matches!(delegate.state, State::Stale));
            assert!(delegate.item(0).is_none());
        });
    }

    #[gpui::test]
    async fn spring_search_preserves_conditions_and_main_locations(executor: BackgroundExecutor) {
        let mut index = BeanIndex::default();
        let location = Location {
            path: "Demo.java".into(),
            range: Default::default(),
        };
        let main = SpringMainClass {
            module: "app".into(),
            ty: "example.Demo".into(),
            location: location.clone(),
        };
        index.beans.push(Bean {
            name: "postalService".into(),
            ty: "example.Delivery".into(),
            module: "shipping".into(),
            location,
            qualifiers: vec!["express".into()],
            profiles: vec!["!prod".into()],
            aliases: vec!["courier".into()],
            primary: true,
            conditional: true,
            factory: true,
            declared_by: None,
            injections: Vec::new(),
            supertypes: Vec::new(),
            annotations: Vec::new(),
            auto_configuration: false,
            boot: false,
            configuration: false,
            test: false,
        });
        let results = Results::build(&index, std::slice::from_ref(&main), Query::All, None);
        let [entry, factory] = results.rows.as_slice() else {
            panic!("expected a main class and a bean")
        };
        assert_eq!(entry.location, main.location);
        assert_eq!(entry.name, "Demo.main()");
        for expected in [
            "@Bean",
            "@Primary",
            "@Qualifier(express)",
            "@Profile(!prod)",
        ] {
            assert!(factory.description.contains(expected));
        }
        for query in ["psvc", "courier", "shipping", "!prod"] {
            assert_eq!(
                results.filter(Query::All, query, executor.clone()).await,
                [1]
            );
        }
        assert!(results.filter(Query::All, "zzz", executor).await.is_empty());
    }

    #[test]
    fn spring_index_changes_even_with_the_same_java_revision() {
        let index = Arc::new(BeanIndex::default());
        let state = State::Indexed(index.clone(), false);
        assert!(state.matches(&State::Indexed(index.clone(), false)));
        assert!(!state.matches(&State::Indexed(Arc::new((*index).clone()), false)));
        assert!(!state.matches(&State::Indexed(index, true)));
        assert!(!state.matches(&State::Stale));
    }
}
