use editor::{Editor, EditorEvent};
use gpui::{
    Action, Entity, EventEmitter, FocusHandle, Focusable, KeyDownEvent, ScrollStrategy,
    UniformListScrollHandle, actions, container_query, uniform_list,
};
use project::maven::{
    MavenDependency, MavenModel, MavenModule, MavenProject, MavenStatus, MavenStore,
    test_run::TestOutcome,
};
use settings::Settings;
use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
    sync::{Arc, Weak},
};
use ui::{ContextMenu, ListItem, PopoverMenu, Tooltip, prelude::*};
use workspace::{
    AppState, Workspace, WorkspaceSettings,
    dock::{DockPosition, Panel, PanelEvent},
};

mod analyzer;
mod build;
mod menu_actions;
mod navigator;

const PHASES: [&str; 9] = [
    "clean", "validate", "compile", "test", "package", "verify", "install", "site", "deploy",
];
#[cfg(test)]
mod tests;

actions!(
    Maven,
    [
        /// Toggles focus on the Maven projects and build console.
        ToggleFocus,
        /// Opens the dependency analyzer for the current Maven reactor.
        OpenDependencyAnalyzer,
        /// Shows the Maven build and synchronization output.
        ToggleBuildPanel,
    ]
);

pub(super) fn init(cx: &mut App) {
    cx.set_global(editor::MavenMenu(menu_actions::pom_menu));
    cx.observe_new(menu_actions::install_reload).detach();
}

fn open_settings(window: &mut Window, cx: &mut App) {
    window.dispatch_action(
        Box::new(zed_actions::OpenSettingsPage {
            page: "Maven".into(),
            target: Some(zed_actions::OpenSettingsAtTarget::User),
        }),
        cx,
    );
}

pub(super) fn register(
    workspace: &mut Workspace,
    window: Option<&mut Window>,
    cx: &mut Context<Workspace>,
) {
    let Some(window) = window else { return };
    if !workspace.project().read(cx).is_local() {
        return;
    }
    workspace.register_action(|workspace, _: &ToggleFocus, window, cx| {
        workspace.toggle_panel_focus::<MavenPanel>(window, cx);
    });
    workspace.register_action(|workspace, _: &OpenDependencyAnalyzer, window, cx| {
        if let Some(panel) = workspace.focus_panel::<MavenPanel>(window, cx) {
            panel.update(cx, |this, cx| this.show(View::Analyzer, cx));
        }
    });
    let store = workspace
        .project()
        .update(cx, |project, cx| project.maven(cx));
    build::register(workspace, &store, window, cx);
    let panel = cx.new(|cx: &mut Context<MavenPanel>| {
        cx.observe_in(&store, window, |this, _, window, cx| {
            if !this.active || this.current(cx).is_none_or(|project| project.stale) {
                this.analyzer.clear_selection();
                this.clear_archive_filter(window, cx);
            }
            if this.active {
                this.refresh(window, cx);
            }
            cx.notify();
        })
        .detach();
        MavenPanel {
            app_state: Arc::downgrade(workspace.app_state()),
            store,
            focus: cx.focus_handle(),
            active: false,
            goals: None,
            analyzer: analyzer::State::default(),
            directory: None,
            module: None,
            model: Weak::new(),
            projects: Vec::new(),
            collapsed_projects: BTreeSet::new(),
            navigator: navigator::Navigator::default(),
            view: if WorkspaceSettings::get_global(cx)
                .tool_windows
                .sidebars
                .unwrap_or(true)
            {
                View::Projects
            } else {
                View::EffectivePom
            },
            rows: Rows::default(),
            projects_scroll: UniformListScrollHandle::new(),
            scroll: UniformListScrollHandle::new(),
            cursor: 0,
            in_projects: false,
        }
    });
    workspace.add_panel(panel, window, cx);
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum View {
    Projects,
    EffectivePom,
    Lifecycle,
    Plugins,
    Dependencies,
    Analyzer,
    Profiles,
    Console,
}

impl View {
    const TABS: [Self; 7] = [
        Self::EffectivePom,
        Self::Lifecycle,
        Self::Plugins,
        Self::Dependencies,
        Self::Profiles,
        Self::Console,
        Self::Analyzer,
    ];

    fn label(self) -> &'static str {
        match self {
            Self::Projects => ui::t("Projects"),
            Self::EffectivePom => ui::t("Effective POM"),
            Self::Lifecycle => ui::t("Lifecycle"),
            Self::Plugins => ui::t("Plugins"),
            Self::Dependencies => ui::t("Dependencies"),
            Self::Profiles => ui::t("Profiles"),
            Self::Console => ui::t("Maven Console"),
            Self::Analyzer => ui::t("Dependency Analyzer"),
        }
    }

    fn icon(self) -> IconName {
        match self {
            Self::Projects => IconName::FolderOpen,
            Self::EffectivePom => IconName::FileCode,
            Self::Lifecycle => IconName::ListTodo,
            Self::Plugins => IconName::Blocks,
            Self::Dependencies => IconName::Box,
            Self::Profiles => IconName::CheckDouble,
            Self::Console => IconName::Terminal,
            Self::Analyzer => IconName::GitGraph,
        }
    }
}

#[derive(Clone, PartialEq)]
enum RowAction {
    None,
    Expand,
    Goal(String),
    Describe(String),
    Profile(String, bool),
}

struct Row {
    label: String,
    detail: String,
    depth: usize,
    action: RowAction,
}

#[derive(Default)]
struct Rows {
    items: Vec<Row>,
    visible: Vec<usize>,
    collapsed: BTreeSet<usize>,
}

impl Rows {
    fn add(
        &mut self,
        label: impl Into<String>,
        detail: impl Into<String>,
        depth: usize,
        action: RowAction,
    ) {
        self.items.push(Row {
            label: label.into(),
            detail: detail.into(),
            depth,
            action,
        });
    }

    fn group(&mut self, label: &str, count: usize) {
        self.add(
            label,
            count.to_string(),
            0,
            if count == 0 {
                RowAction::None
            } else {
                RowAction::Expand
            },
        );
    }

    fn update_visible(&mut self) {
        self.visible.clear();
        let mut hidden_below = None;
        for (index, row) in self.items.iter().enumerate() {
            if hidden_below.is_some_and(|depth| row.depth > depth) {
                continue;
            }
            hidden_below = self.collapsed.contains(&index).then_some(row.depth);
            self.visible.push(index);
        }
    }

    fn dependencies(&mut self, label: &str, dependencies: &[MavenDependency]) {
        self.group(label, dependencies.len());
        let mut pending = dependencies
            .iter()
            .rev()
            .map(|dep| (dep, 1))
            .collect::<Vec<_>>();
        while let Some((dependency, depth)) = pending.pop() {
            let mut detail = dependency.scope.clone();
            if dependency.optional {
                detail.push_str(" · ");
                detail.push_str(ui::t("Optional"));
            }
            let expandable = !dependency.children.is_empty();
            if expandable && depth > 1 {
                self.collapsed.insert(self.items.len());
            }
            self.add(
                &dependency.coordinate,
                detail,
                depth,
                if expandable {
                    RowAction::Expand
                } else {
                    RowAction::None
                },
            );
            if let Some(origin) = &dependency.origin {
                self.add(ui::t("Version source"), origin, depth + 1, RowAction::None);
            }
            for exclusion in &dependency.exclusions {
                self.add(ui::t("Exclusion"), exclusion, depth + 1, RowAction::None);
            }
            pending.extend(
                dependency
                    .children
                    .iter()
                    .rev()
                    .map(|child| (child, depth + 1)),
            );
        }
    }

    fn build(view: View, model: Option<&MavenModel>, module: Option<&MavenModule>) -> Self {
        let mut rows = Self::default();
        match view {
            View::Projects | View::Console | View::Analyzer => {}
            View::Lifecycle => {
                for phase in PHASES {
                    rows.add(phase, "", 0, RowAction::Goal(phase.to_owned()));
                }
            }
            View::Profiles => {
                if let Some(model) = model {
                    for profile in &model.profiles {
                        let source = profile.module.as_ref().map_or_else(
                            || profile.source.clone(),
                            |module| format!("{module} · {}", profile.source),
                        );
                        rows.add(
                            &profile.id,
                            source,
                            0,
                            RowAction::Profile(profile.id.clone(), profile.active),
                        );
                    }
                }
            }
            View::EffectivePom => {
                if let Some(module) = module {
                    rows.add(
                        ui::t("Coordinates"),
                        module.coordinate(),
                        0,
                        RowAction::None,
                    );
                    rows.add(ui::t("Packaging"), &module.packaging, 0, RowAction::None);
                    if let Some(parent) = &module.parent {
                        rows.add(ui::t("Parent"), parent, 0, RowAction::None);
                    }
                    for (label, path) in [
                        (ui::t("Source directory"), &module.source_directory),
                        (
                            ui::t("Test source directory"),
                            &module.test_source_directory,
                        ),
                        (ui::t("Output directory"), &module.output_directory),
                        (
                            ui::t("Test output directory"),
                            &module.test_output_directory,
                        ),
                    ] {
                        if let Some(path) = path {
                            rows.add(label, path.display().to_string(), 0, RowAction::None);
                        }
                    }
                    for (label, paths) in [
                        (ui::t("Resources"), &module.resources),
                        (ui::t("Test resources"), &module.test_resources),
                    ] {
                        for path in paths {
                            rows.add(label, path.display().to_string(), 0, RowAction::None);
                        }
                    }
                    if !module.modules.is_empty() {
                        rows.group(ui::t("Aggregated modules"), module.modules.len());
                        for child in &module.modules {
                            rows.add(child, "", 1, RowAction::None);
                        }
                    }
                }
            }
            View::Plugins => {
                if let Some(module) = module {
                    for plugin in &module.plugins {
                        if plugin.goals.is_empty() {
                            rows.add(
                                &plugin.coordinate,
                                ui::t("Load plugin goals"),
                                0,
                                RowAction::Describe(plugin.coordinate.clone()),
                            );
                            continue;
                        }
                        rows.group(&plugin.coordinate, plugin.goals.len());
                        for goal in &plugin.goals {
                            rows.add(
                                goal,
                                "",
                                1,
                                RowAction::Goal(format!("{}:{goal}", plugin.coordinate)),
                            );
                        }
                        rows.add(
                            ui::t("Load plugin goals"),
                            "",
                            1,
                            RowAction::Describe(plugin.coordinate.clone()),
                        );
                    }
                }
            }
            View::Dependencies => {
                if let Some(module) = module {
                    rows.dependencies(ui::t("Dependency tree"), &module.tree);
                    rows.dependencies(ui::t("Direct dependencies"), &module.dependencies);
                    rows.dependencies(ui::t("Dependency management"), &module.managed);
                }
            }
        }
        rows.update_visible();
        rows
    }
}

#[derive(Clone, PartialEq)]
struct ProjectRow {
    directory: PathBuf,
    module: Option<String>,
    revision: Option<u64>,
    restored: Option<std::time::SystemTime>,
    label: String,
    detail: String,
}

impl ProjectRow {
    fn append_project(
        rows: &mut Vec<Self>,
        directory: &Path,
        model: Option<&MavenModel>,
        revision: u64,
        restored: Option<std::time::SystemTime>,
        collapsed: bool,
    ) {
        rows.push(Self {
            directory: directory.to_owned(),
            module: None,
            revision: model.map(|_| revision),
            restored,
            label: directory
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned(),
            detail: directory.display().to_string(),
        });
        if !collapsed && let Some(model) = model {
            rows.extend(model.modules.iter().map(|module| Self {
                directory: directory.to_owned(),
                module: Some(module_id(module)),
                revision: None,
                restored: None,
                label: module.artifact_id.clone(),
                detail: module.coordinate(),
            }));
        }
    }
}

struct MavenPanel {
    app_state: Weak<AppState>,
    store: Entity<MavenStore>,
    focus: FocusHandle,
    active: bool,
    goals: Option<Entity<Editor>>,
    analyzer: analyzer::State,
    directory: Option<PathBuf>,
    module: Option<String>,
    model: Weak<MavenModel>,
    navigator: navigator::Navigator,
    projects: Vec<ProjectRow>,
    collapsed_projects: BTreeSet<PathBuf>,
    view: View,
    rows: Rows,
    projects_scroll: UniformListScrollHandle,
    scroll: UniformListScrollHandle,
    cursor: usize,
    in_projects: bool,
}

// Only group cached children for display. Command ownership comes exclusively
// from the live reactor, and an already running child must stay visible.
fn navigation_roots(store: &MavenStore) -> impl Iterator<Item = &MavenProject> {
    let members = store
        .roots()
        .filter_map(|project| project.snapshot.as_ref())
        .flat_map(|data| {
            data.snapshot
                .modules
                .iter()
                .map(|module| data.worktree.join(&module.directory))
                .filter(|directory| directory != &data.root)
        })
        .collect::<BTreeSet<_>>();
    store.roots().filter(move |project| {
        project.status != MavenStatus::Discovered || !members.contains(&project.directory)
    })
}

fn module_id(module: &MavenModule) -> String {
    format!("{}:{}", module.group_id, module.artifact_id)
}

impl MavenPanel {
    fn current<'a>(&self, cx: &'a App) -> Option<&'a MavenProject> {
        self.store.read(cx).get(self.directory.as_deref()?)
    }

    fn selected_module<'a>(&self, model: &'a MavenModel) -> Option<&'a MavenModule> {
        if let Some(module) = &self.module {
            model
                .modules
                .iter()
                .find(|candidate| module_id(candidate) == *module)
        } else {
            model
                .modules
                .get(model.root_index(self.directory.as_deref()?)?)
        }
    }

    fn busy(&self, cx: &App) -> bool {
        self.store.read(cx).running().is_some()
    }

    fn can_execute(&self, cx: &App) -> bool {
        self.can_sync(cx)
            && self
                .current(cx)
                .is_some_and(|project| !project.requires_sync())
    }

    fn can_sync(&self, cx: &App) -> bool {
        self.store.read(cx).enabled()
            && self
                .directory
                .as_deref()
                .is_some_and(|directory| !self.store.read(cx).excluded(directory))
            && !self.busy(cx)
            && self
                .current(cx)
                .is_some_and(|project| project.status != MavenStatus::Restricted)
    }

    fn refresh(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let store = self.store.read(cx);
        let current = navigation_roots(store)
            .find(|reactor| Some(&reactor.directory) == self.directory.as_ref());
        let directory = current
            .or_else(|| navigation_roots(store).next())
            .map(|project| project.directory.clone());
        let model = directory
            .as_deref()
            .and_then(|path| store.get(path))
            .and_then(|project| project.model.clone());
        let changed = self.directory != directory;
        let removed = self.module.is_some()
            && model
                .as_ref()
                .is_none_or(|model| self.selected_module(model).is_none());
        let roots_changed = !navigation_roots(store)
            .map(|project| {
                (
                    &project.directory,
                    project.model.as_ref().map(|_| project.revision),
                    project.snapshot.as_ref().map(|data| data.snapshot.imported),
                )
            })
            .eq(self
                .projects
                .iter()
                .filter(|row| row.module.is_none())
                .map(|row| (&row.directory, row.revision, row.restored)));
        let new_model = model.as_ref().map(Arc::downgrade).unwrap_or_default();
        let model_changed = changed || removed || !self.model.ptr_eq(&new_model);
        if roots_changed
            || model_changed
            || self.navigator.ignored != store.settings().ignored_projects
        {
            self.rebuild_projects(cx);
        }
        if model_changed {
            if changed || removed {
                self.directory = directory;
                self.module = None;
                if let Some(goals) = &self.goals {
                    goals.update(cx, |editor, cx| editor.set_text("", window, cx));
                }
            }
            self.model = new_model;
            self.rebuild_rows(cx);
        }
        self.refresh_analysis(cx);
        if self.view == View::Console && self.scroll.is_scrolled_to_end().unwrap_or(true) {
            self.scroll.scroll_to_bottom();
        }
    }

    fn rebuild_projects(&mut self, cx: &App) {
        self.navigator.rebuild(self.store.read(cx));
        self.projects.clear();
        self.collapsed_projects
            .retain(|directory| self.store.read(cx).get(directory).is_some());
        for project in navigation_roots(self.store.read(cx)) {
            ProjectRow::append_project(
                &mut self.projects,
                &project.directory,
                project.model.as_deref(),
                project.revision,
                project.snapshot.as_ref().map(|data| data.snapshot.imported),
                self.collapsed_projects.contains(&project.directory),
            );
        }
    }

    fn toggle_project(&mut self, target: &ProjectRow, window: &mut Window, cx: &mut Context<Self>) {
        if target.module.is_some() || self.busy(cx) || !self.projects.contains(target) {
            return;
        }
        if !self.collapsed_projects.remove(&target.directory) {
            self.collapsed_projects.insert(target.directory.clone());
        }
        self.rebuild_projects(cx);
        self.in_projects = true;
        self.cursor = self
            .projects
            .iter()
            .position(|row| row == target)
            .unwrap_or_default();
        self.projects_scroll
            .scroll_to_item(self.cursor, ScrollStrategy::Nearest);
        window.focus(&self.focus, cx);
        cx.notify();
    }

    fn rebuild_rows(&mut self, cx: &mut Context<Self>) {
        self.analyzer.reset();
        if self.view == View::Analyzer {
            self.rebuild_analyzer(cx);
        }
        let model = self
            .current(cx)
            .and_then(|project| project.model.as_deref());
        self.rows = Rows::build(
            self.view,
            model,
            model.and_then(|model| self.selected_module(model)),
        );
        self.cursor = 0;
        self.in_projects = self.view == View::Projects;
        if self.view == View::Console {
            self.scroll.scroll_to_bottom();
        } else {
            self.scroll.scroll_to_item(0, ScrollStrategy::Top);
        }
    }

    fn select_project(&mut self, target: &ProjectRow, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy(cx) || !self.projects.contains(target) {
            return;
        }
        let changed = Some(&target.directory) != self.directory.as_ref();
        if changed && let Some(goals) = &self.goals {
            goals.update(cx, |editor, cx| editor.set_text("", window, cx));
        }
        self.clear_archive_filter(window, cx);
        self.directory = Some(target.directory.clone());
        self.module = target.module.clone();
        if changed {
            self.model = self
                .current(cx)
                .and_then(|project| project.model.as_ref())
                .map(Arc::downgrade)
                .unwrap_or_default();
        }
        self.show(
            if self.view == View::Projects || changed {
                View::EffectivePom
            } else {
                self.view
            },
            cx,
        );
        window.focus(&self.focus, cx);
    }

    fn show(&mut self, view: View, cx: &mut Context<Self>) {
        self.view = view;
        self.rebuild_rows(cx);
        cx.notify();
    }

    fn sync(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.can_sync(cx)
            && let Some(directory) = &self.directory
        {
            let pom = self
                .current(cx)
                .and_then(|project| project.model.as_deref())
                .and_then(|model| self.selected_module(model))
                .and_then(MavenModule::directory)
                .map(|target| target.join("pom.xml"))
                .filter(|pom| {
                    self.store
                        .read(cx)
                        .target_for_pom(pom)
                        .is_some_and(|(root, _)| &root.directory == directory)
                })
                .unwrap_or_else(|| directory.join("pom.xml"));
            menu_actions::sync_pom(&self.store, &pom, window, cx);
            if self.view != View::Projects {
                self.show(View::Console, cx);
            }
        }
    }

    fn run(&mut self, cx: &mut Context<Self>) {
        if self.can_execute(cx)
            && !(self.view == View::Projects
                && self.current(cx).is_some_and(|project| project.stale))
            && let (Some(directory), Some(editor)) = (&self.directory, &self.goals)
        {
            let goals = editor.read(cx).text(cx);
            if !goals.trim().is_empty() {
                self.store.update(cx, |store, cx| {
                    store.run(directory, self.module.clone(), goals.trim(), cx)
                });
                if self.view != View::Projects || !self.busy(cx) {
                    self.show(View::Console, cx);
                }
            }
        }
    }

    fn set_profile(&mut self, id: &str, active: Option<bool>, cx: &mut Context<Self>) {
        if self.can_execute(cx)
            && let Some(directory) = &self.directory
        {
            self.store
                .update(cx, |store, cx| store.set_profile(directory, id, active, cx));
        }
    }

    fn activate(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        if self.in_projects {
            if let Some(target) = self.projects.get(index).cloned() {
                self.select_project(&target, window, cx);
            }
            return;
        }
        let Some(&item) = self.rows.visible.get(index) else {
            return;
        };
        let Some(row) = self.rows.items.get(item) else {
            return;
        };
        self.cursor = index;
        window.focus(&self.focus, cx);
        match row.action.clone() {
            RowAction::None => {}
            RowAction::Describe(plugin) => {
                if self.can_execute(cx)
                    && let Some(directory) = &self.directory
                {
                    self.store.update(cx, |store, cx| {
                        store.describe_plugin(directory, &plugin, cx)
                    });
                }
            }
            RowAction::Expand => {
                if !self.rows.collapsed.remove(&item) {
                    self.rows.collapsed.insert(item);
                }
                self.rows.update_visible();
            }
            RowAction::Goal(goal) => {
                if self.can_execute(cx)
                    && let Some(editor) = &self.goals
                {
                    editor.update(cx, |editor, cx| editor.set_text(goal, window, cx));
                    window.focus(&editor.focus_handle(cx), cx);
                }
            }
            RowAction::Profile(id, active) => {
                let requested = self
                    .current(cx)
                    .and_then(|project| project.profiles.get(&id))
                    .copied()
                    .unwrap_or(active);
                self.set_profile(&id, Some(!requested), cx);
            }
        }
        cx.notify();
    }

    fn key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if event.keystroke.modifiers.modified() {
            return;
        }
        let key = event.keystroke.key.as_str();
        if key == "escape" {
            if self.focus.is_focused(window) {
                if self.view == View::Projects {
                    self.navigator.input = false;
                } else {
                    self.show(View::Projects, cx);
                }
            }
            window.focus(&self.focus, cx);
        } else if !self.focus.is_focused(window) {
            return;
        } else if self.view == View::Projects && key != "/" {
            if self.tree_key(key, window, cx) {
                cx.stop_propagation();
            }
            return;
        } else if self.view == View::Analyzer
            && !self.in_projects
            && self.analyzer_key(key, window, cx)
        {
            cx.stop_propagation();
            cx.notify();
            return;
        } else if key == "/" {
            self.navigator.input = true;
            if let Some(goals) = &self.goals {
                window.focus(&goals.focus_handle(cx), cx);
            }
        } else if key == "left" || key == "right" {
            if self.in_projects
                && let Some(target) = self.projects.get(self.cursor).cloned()
                && self.project_expanded(&target, cx) == Some(key == "left")
            {
                self.toggle_project(&target, window, cx);
                cx.stop_propagation();
                return;
            }
            self.in_projects = key == "left" || self.view == View::Projects;
            self.cursor = 0;
        } else if key == "enter" || key == "space" {
            self.activate(self.cursor, window, cx);
        } else {
            let (count, scroll) = if self.in_projects {
                (self.projects.len(), &self.projects_scroll)
            } else {
                let count = if self.view == View::Console {
                    self.current(cx).map_or(0, |p| p.console.len())
                } else {
                    self.rows.visible.len()
                };
                (count, &self.scroll)
            };
            self.cursor = match key {
                "up" => self.cursor.saturating_sub(1),
                "down" => (self.cursor + 1).min(count.saturating_sub(1)),
                "home" => 0,
                "end" => count.saturating_sub(1),
                _ => return,
            };
            scroll.scroll_to_item(self.cursor, ScrollStrategy::Nearest);
        }
        cx.stop_propagation();
        cx.notify();
    }

    fn project_expanded(&self, target: &ProjectRow, cx: &App) -> Option<bool> {
        if target.module.is_some()
            || self
                .store
                .read(cx)
                .get(&target.directory)?
                .model
                .as_ref()?
                .modules
                .is_empty()
        {
            return None;
        }
        Some(!self.collapsed_projects.contains(&target.directory))
    }

    fn project_list(&self, cx: &Context<Self>) -> impl IntoElement {
        uniform_list(
            "maven-projects",
            self.projects.len(),
            cx.processor(|this, range: std::ops::Range<usize>, window, cx| {
                range
                    .filter_map(|index| {
                        let target = this.projects.get(index)?.clone();
                        let selected = Some(&target.directory) == this.directory.as_ref()
                            && target.module == this.module;
                        let is_module = target.module.is_some();
                        let focused = this.in_projects
                            && index == this.cursor
                            && this.focus.is_focused(window);
                        Some(
                            ListItem::new(("maven-project", index))
                                .height(rems_from_px(26_f32))
                                .inset(true)
                                .indent_level(1 + usize::from(is_module))
                                .indent_step_size(px(18.))
                                .when_some(this.project_expanded(&target, cx), |item, expanded| {
                                    let target = target.clone();
                                    item.toggle(expanded)
                                        .always_show_disclosure_icon(true)
                                        .on_toggle(cx.listener(move |this, _, window, cx| {
                                            cx.stop_propagation();
                                            this.toggle_project(&target, window, cx);
                                        }))
                                })
                                .toggle_state(selected || focused)
                                .disabled(this.busy(cx) && !selected)
                                .aria_role(gpui::Role::Button)
                                .aria_label(target.detail.clone())
                                .when(focused, |item| item.aria_active_descendant())
                                .tooltip(Tooltip::text(target.detail.clone()))
                                .start_slot(
                                    Icon::new(if is_module {
                                        IconName::Box
                                    } else {
                                        IconName::Maven
                                    })
                                    .color(if selected {
                                        Color::Accent
                                    } else {
                                        Color::Muted
                                    })
                                    .size(IconSize::Small),
                                )
                                .child(
                                    Label::new(target.label.clone())
                                        .truncate()
                                        .size(LabelSize::Small),
                                )
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.select_project(&target, window, cx)
                                })),
                        )
                    })
                    .collect::<Vec<_>>()
            }),
        )
        .track_scroll(&self.projects_scroll)
        .size_full()
    }

    fn render_row(&self, index: usize, window: &Window, cx: &Context<Self>) -> Option<AnyElement> {
        let focused = !self.in_projects && self.cursor == index && self.focus.is_focused(window);
        if self.view == View::Console {
            let line = self.current(cx)?.console.get(index)?.clone();
            let color = if line.contains("[ERROR]") {
                Color::Error
            } else if line.contains("[WARNING]") {
                Color::Warning
            } else {
                Color::Default
            };
            return Some(
                h_flex()
                    .id(("maven-log", index))
                    .h_5()
                    .w_full()
                    .px_2()
                    .when(focused, |row| {
                        row.bg(cx.theme().colors().ghost_element_selected)
                    })
                    .child(
                        Label::new(line.clone())
                            .size(LabelSize::Small)
                            .color(color)
                            .truncate(),
                    )
                    .tooltip(Tooltip::text(line))
                    .into_any_element(),
            );
        }
        let &item = self.rows.visible.get(index)?;
        let row = self.rows.items.get(item)?;
        let (icon, color) = match &row.action {
            RowAction::Expand => (
                if self.rows.collapsed.contains(&item) {
                    IconName::ChevronRight
                } else {
                    IconName::ChevronDown
                },
                Color::Muted,
            ),
            RowAction::Goal(_) => (IconName::Terminal, Color::Accent),
            RowAction::Describe(_) => (IconName::CloudDownload, Color::Muted),
            RowAction::Profile(_, true) => (IconName::Check, Color::Success),
            RowAction::Profile(_, false) => (IconName::Circle, Color::Muted),
            RowAction::None => (
                if self.view == View::Dependencies {
                    IconName::Box
                } else {
                    IconName::Dash
                },
                Color::Muted,
            ),
        };
        let mut detail = row.detail.clone();
        let mut item_view = ListItem::new(("maven-detail", index))
            .height(rems_from_px(26_f32))
            .indent_level(row.depth.min(7))
            .toggle_state(focused)
            .when(focused, |item| item.aria_active_descendant())
            .start_slot(Icon::new(icon).size(IconSize::Small).color(color));
        match &row.action {
            RowAction::Profile(id, active) => {
                item_view = item_view
                    .aria_role(gpui::Role::CheckBox)
                    .aria_checked(*active)
                    .disabled(!self.can_execute(cx));
                if let Some(&enabled) = self.current(cx)?.profiles.get(id) {
                    let state = if enabled {
                        ui::t("Enabled")
                    } else {
                        ui::t("Disabled")
                    };
                    detail = format!("{state} · {detail}");
                    let id = id.clone();
                    item_view = item_view.end_slot(
                        IconButton::new(("maven-profile-reset", index), IconName::RotateCcw)
                            .aria_label(ui::t("Reset profile override"))
                            .tooltip(Tooltip::text(ui::t("Reset profile override")))
                            .disabled(!self.can_execute(cx))
                            .tab_index(0_isize)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                this.set_profile(&id, None, cx);
                            })),
                    );
                }
            }
            RowAction::Goal(_) => {
                item_view = item_view
                    .aria_role(gpui::Role::Button)
                    .disabled(!self.can_execute(cx));
                detail = ui::t("Use goal").into();
            }
            RowAction::Describe(_) | RowAction::Expand => {
                item_view = item_view.aria_role(gpui::Role::Button)
            }
            RowAction::None => item_view = item_view.selectable(false),
        }
        let description = format!("{}  {detail}", row.label);
        let action = row.action.clone();
        let view = self.view;
        Some(
            item_view
                .aria_label(description.clone())
                .tooltip(Tooltip::text(description))
                .child(
                    h_flex()
                        .w_full()
                        .min_w_0()
                        .gap_2()
                        .child(
                            Label::new(row.label.clone())
                                .size(LabelSize::Small)
                                .truncate()
                                .when(row.action == RowAction::Expand, |label| {
                                    label.weight(gpui::FontWeight::MEDIUM)
                                }),
                        )
                        .when(!detail.is_empty(), |line| {
                            line.child(
                                Label::new(detail)
                                    .size(LabelSize::Small)
                                    .color(Color::Muted)
                                    .truncate(),
                            )
                        }),
                )
                .on_click(cx.listener(move |this, _, window, cx| {
                    if this.view == view
                        && this.rows.visible.get(index) == Some(&item)
                        && this
                            .rows
                            .items
                            .get(item)
                            .is_some_and(|row| row.action == action)
                    {
                        this.in_projects = false;
                        this.activate(index, window, cx);
                    }
                }))
                .into_any_element(),
        )
    }

    fn import_button(&self, id: &'static str, cx: &Context<Self>) -> Button {
        let (label, icon) = if self
            .current(cx)
            .is_some_and(|project| project.model.is_some() || project.requires_sync())
        {
            (ui::t("Sync Maven projects"), IconName::RotateCw)
        } else {
            (ui::t("Import Maven project"), IconName::CloudDownload)
        };
        Button::new(id, label)
            .start_icon(Icon::new(icon).size(IconSize::Small))
            .disabled(!self.can_sync(cx))
            .tab_index(0_isize)
            .on_click(cx.listener(|this, _, window, cx| this.sync(window, cx)))
    }

    fn contents(&self, sidebar: bool, cx: &Context<Self>) -> AnyElement {
        let project = self.current(cx);
        let empty = if !self.store.read(cx).enabled() {
            ui::t("Maven is unavailable in this workspace")
        } else if let Some(project) = project {
            let count = if self.view == View::Console {
                project.console.len()
            } else {
                self.rows.visible.len()
            };
            if self.view == View::Projects {
                return self.project_list(cx).into_any_element();
            } else if project.status == MavenStatus::Restricted {
                ui::t("Trust this project to import or run Maven goals")
            } else if self.view == View::Analyzer && project.stale {
                ui::t("Sync Maven to refresh dependency paths")
            } else if self.view == View::Analyzer
                && let Some(model) = &project.model
            {
                return self.analyzer_view(project, model, sidebar, cx);
            } else if count > 0 {
                return uniform_list(
                    "maven-details",
                    count,
                    cx.processor(|this, range: std::ops::Range<usize>, window, cx| {
                        range
                            .filter_map(|index| this.render_row(index, window, cx))
                            .collect::<Vec<_>>()
                    }),
                )
                .track_scroll(&self.scroll)
                .size_full()
                .into_any_element();
            } else if let MavenStatus::Failed(_) = &project.status {
                ui::t("Maven failed. Check the console or retry the import.")
            } else if self.busy(cx) {
                ui::t("Waiting for Maven…")
            } else if project.requires_sync() {
                ui::t("Sync before running a goal")
            } else if project.model.is_none() {
                ui::t("Import the project to view its Maven model")
            } else {
                match self.view {
                    View::Console => ui::t("No Maven output yet"),
                    View::Profiles => ui::t("No Maven profiles found"),
                    View::Plugins => ui::t("No Maven plugins found"),
                    _ => ui::t("No Maven model available"),
                }
            }
        } else {
            ui::t("Open a local project containing pom.xml")
        };
        v_flex()
            .size_full()
            .gap_2()
            .justify_center()
            .items_center()
            .px_3()
            .child(Label::new(empty).size(LabelSize::Small).color(Color::Muted))
            .when(
                self.can_sync(cx) && project.is_some_and(|p| p.model.is_none()),
                |body| {
                    body.child(
                        self.import_button("maven-import", cx)
                            .style(ButtonStyle::Filled),
                    )
                },
            )
            .into_any_element()
    }

    fn tabs(&self, compact: bool, cx: &Context<Self>) -> AnyElement {
        if compact {
            let panel = cx.weak_entity();
            return PopoverMenu::new("maven-views")
                .trigger(
                    Button::new("maven-view", self.view.label())
                        .label_size(LabelSize::Small)
                        .tab_index(0_isize)
                        .end_icon(Icon::new(IconName::ChevronDown).size(IconSize::XSmall)),
                )
                .menu(move |window, cx| {
                    Some(ContextMenu::build(window, cx, |mut menu, _, cx| {
                        let Some(panel) = panel.upgrade() else {
                            return menu;
                        };
                        for view in std::iter::once(View::Projects).chain(View::TABS) {
                            let panel = panel.clone();
                            menu = menu.toggleable_entry(
                                view.label(),
                                panel.read(cx).view == view,
                                IconPosition::End,
                                None,
                                move |_, cx| {
                                    panel.update(cx, |this, cx| this.show(view, cx));
                                },
                            );
                        }
                        menu
                    }))
                })
                .into_any_element();
        }
        h_flex()
            .gap_1()
            .children(View::TABS.into_iter().enumerate().map(|(index, view)| {
                Button::new(("maven-tab", index), view.label())
                    .toggle_state(view == self.view)
                    .label_size(LabelSize::Small)
                    .tab_index(0_isize)
                    .on_click(cx.listener(move |this, _, _, cx| this.show(view, cx)))
            }))
            .into_any_element()
    }

    fn toolbar(&self, compact: bool, sidebar: bool, cx: &Context<Self>) -> impl IntoElement {
        let enabled = self.can_execute(cx);
        let project = self.current(cx);
        let offline = project.is_some_and(|project| project.offline);
        let failed =
            project.is_some_and(|project| matches!(project.status, MavenStatus::Failed(_)));
        let sync_label = if failed {
            ui::t("Retry")
        } else {
            ui::t("Sync Maven projects")
        };
        let controls = if sidebar {
            ui::tool_window_header(ui::t("Maven"), cx)
                .debug_selector(|| "maven-sidebar-header".into())
                .child(
                    IconButton::toolbar(
                        "maven-back",
                        IconName::ArrowLeft,
                        ui::t("Show Maven projects"),
                    )
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.show(View::Projects, cx);
                        window.focus(&this.focus, cx);
                    })),
                )
                .child(
                    div().min_w_0().flex_1().overflow_hidden().child(
                        Label::new(ui::t("Maven"))
                            .weight(gpui::FontWeight::SEMIBOLD)
                            .truncate(),
                    ),
                )
        } else {
            h_flex()
                .id("maven-controls")
                .role(gpui::Role::Toolbar)
                .aria_label(ui::t("Maven"))
                .tab_group()
                .flex_none()
                .gap_1()
        };
        let controls = controls
            .when(!compact && !sidebar, |bar| {
                bar.child(Label::new("Maven").weight(gpui::FontWeight::MEDIUM).mr_2())
            })
            .child(
                IconButton::toolbar("maven-sync", IconName::RotateCw, sync_label)
                    .disabled(!self.can_sync(cx))
                    .icon_color(if failed {
                        Color::Warning
                    } else if sidebar {
                        Color::Muted
                    } else {
                        Color::Default
                    })
                    .on_click(cx.listener(|this, _, window, cx| this.sync(window, cx))),
            )
            .child(
                IconButton::toolbar("maven-offline", IconName::Disconnected, ui::t("Offline"))
                    .tooltip(Tooltip::text(ui::t("Toggle Maven offline mode and sync")))
                    .toggle_state(offline)
                    .disabled(!enabled)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if this.can_execute(cx)
                            && let Some(directory) = &this.directory
                        {
                            this.store
                                .update(cx, |store, cx| store.set_offline(directory, !offline, cx));
                        }
                    })),
            )
            .child(
                IconButton::toolbar(
                    "maven-settings",
                    IconName::Settings,
                    ui::t("Maven settings"),
                )
                .on_click(|_, window, cx| open_settings(window, cx)),
            )
            .when(sidebar, |bar| {
                bar.child(
                    IconButton::toolbar("maven-close", IconName::Dash, ui::t("Hide Tool Window"))
                        .on_click(cx.listener(|_, _, _, cx| cx.emit(PanelEvent::Close))),
                )
            });
        (if sidebar { v_flex() } else { h_flex() })
            .w_full()
            .flex_shrink_0()
            .when(!sidebar, |bar| bar.px_2().py_1())
            .when(sidebar, |bar| bar.pb_1())
            .gap_1()
            .child(controls)
            .child(self.goals_bar(sidebar, cx))
    }

    fn goals_bar(&self, sidebar: bool, cx: &Context<Self>) -> impl IntoElement {
        let enabled = self.can_execute(cx)
            && (self.view != View::Projects
                || self.current(cx).is_some_and(|project| !project.stale));
        let has_goal = self
            .goals
            .as_ref()
            .is_some_and(|editor| !editor.read(cx).text(cx).trim().is_empty());
        h_flex()
            .min_w_0()
            .when(sidebar, |bar| bar.w_full().px_2())
            .when(!sidebar, |bar| bar.flex_1())
            .child(
                h_flex()
                    .debug_selector(|| "maven-goals".into())
                    .h_6()
                    .min_w_0()
                    .flex_1()
                    .when(!sidebar, |field| field.ml_1())
                    .mr_1()
                    .px_1p5()
                    .gap_1()
                    .border_1()
                    .border_color(cx.theme().colors().border_variant)
                    .rounded_md()
                    .bg(cx.theme().colors().editor_background)
                    .child(
                        Icon::new(IconName::Terminal)
                            .size(IconSize::Small)
                            .color(Color::Muted),
                    )
                    .children(self.goals.clone()),
            )
            .map(|bar| {
                if self.busy(cx) {
                    bar.child(
                        Button::new("maven-cancel", ui::t("Cancel"))
                            .tab_index(0_isize)
                            .label_size(LabelSize::Small)
                            .start_icon(
                                Icon::new(IconName::Stop)
                                    .color(Color::Error)
                                    .size(IconSize::Small),
                            )
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.store.update(cx, |store, cx| store.cancel(cx))
                            })),
                    )
                } else {
                    bar.child(
                        Button::new("maven-run", ui::t("Run"))
                            .tab_index(0_isize)
                            .label_size(LabelSize::Small)
                            .disabled(!enabled || !has_goal)
                            .start_icon(
                                Icon::new(IconName::PlayFilled)
                                    .color(Color::Success)
                                    .size(IconSize::Small),
                            )
                            .on_click(cx.listener(|this, _, _, cx| this.run(cx))),
                    )
                }
            })
    }

    fn status(
        &self,
        project: &MavenProject,
        compact: bool,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let (mut message, color) = match &project.status {
            _ if self.store.read(cx).excluded(&project.directory) => {
                (ui::t("Ignored project").to_owned(), Color::Muted)
            }
            MavenStatus::Discovered if project.snapshot.is_some() => {
                (ui::t("Last sync · Read only").to_owned(), Color::Muted)
            }
            MavenStatus::Discovered if project.requires_sync() => (
                ui::t("Sync before running a goal").to_owned(),
                Color::Warning,
            ),
            MavenStatus::Discovered => (ui::t("Not imported").to_owned(), Color::Muted),
            MavenStatus::Syncing => (ui::t("Syncing Maven project…").to_owned(), Color::Accent),
            MavenStatus::Running(goals) => {
                (format!("{} · {goals}", ui::t("Running")), Color::Accent)
            }
            MavenStatus::Ready => (ui::t("Ready").to_owned(), Color::Success),
            MavenStatus::Succeeded => (ui::t("Build succeeded").to_owned(), Color::Success),
            MavenStatus::Tested(outcome) => {
                let (label, _, color) = build::test_status(*outcome);
                (label.to_owned(), color)
            }
            MavenStatus::Failed(reason) => (reason.clone(), Color::Error),
            MavenStatus::Cancelled => (ui::t("Cancelled").to_owned(), Color::Muted),
            MavenStatus::Restricted => (ui::t("Restricted Mode").to_owned(), Color::Warning),
        };
        if project.stale && project.model.is_some() {
            message = format!("{} · {message}", ui::t("Outdated model"));
        }
        if let Some(directory) = self
            .store
            .read(cx)
            .running()
            .filter(|path| *path != project.directory)
        {
            message = format!("{} · {}", ui::t("Running"), directory.display());
        }
        let mut runtime = Vec::new();
        if let Some(launcher) = &project.launcher {
            runtime.push(launcher.clone());
        }
        if let Some(version) = &project.version {
            runtime.push(format!("Maven {version}"));
        }
        if let Some(java) = &project.java_version {
            runtime.push(format!("Java {java}"));
        }
        let runtime = runtime.join(" · ");
        let store = self.store.read(cx);
        let settings = store.settings();
        let java = store.java_settings(project, cx);
        let sdk = store.java_snapshot(project, cx);
        let mut description = format!("{message}\n{runtime}");
        let roles = [
            (
                ui::t("Maven importer JDK"),
                java.and_then(|config| config.maven_importer.as_deref())
                    .or(settings.importer_java_home.as_deref()),
                project.importer_java_version.as_deref(),
            ),
            (
                ui::t("Maven runner JDK"),
                java.and_then(|config| config.maven_runner.as_deref())
                    .or(settings.runner_java_home.as_deref()),
                project.runner_java_version.as_deref(),
            ),
            (
                ui::t("Project SDK"),
                java.and_then(|config| config.sdk.as_deref()).or_else(|| {
                    sdk.as_ref()
                        .and_then(|snapshot| snapshot.default_sdk.as_deref())
                        .and_then(|path| path.to_str())
                }),
                None,
            ),
            (
                ui::t("Maven toolchains"),
                java.and_then(|config| config.maven_toolchain.as_deref())
                    .or(settings.toolchains.as_deref()),
                None,
            ),
        ];
        for (label, value, version) in roles {
            let value = value.unwrap_or_else(|| ui::t("Default"));
            description.push_str(&format!("\n{label} · {value}"));
            if let Some(version) = version {
                description.push_str(&format!(" ({version})"));
            }
        }
        h_flex()
            .w_full()
            .flex_shrink_0()
            .px_2()
            .py_0p5()
            .gap_2()
            .id("maven-status")
            .border_t_1()
            .border_color(cx.theme().colors().border_variant)
            .child(
                Label::new(message)
                    .size(LabelSize::Small)
                    .color(color)
                    .truncate()
                    .flex_1(),
            )
            .when(project.offline, |bar| {
                bar.child(
                    Label::new(ui::t("Offline"))
                        .size(LabelSize::Small)
                        .color(Color::Warning),
                )
            })
            .when(
                self.view == View::Console && !project.console.is_empty(),
                |bar| {
                    bar.child(
                        IconButton::new("copy-maven-log", IconName::Copy)
                            .aria_label(ui::t("Copy Maven console"))
                            .tooltip(Tooltip::text(ui::t("Copy Maven console")))
                            .on_click(cx.listener(|this, _, _, cx| {
                                if let Some(project) = this.current(cx) {
                                    let text = project
                                        .console
                                        .iter()
                                        .map(String::as_str)
                                        .collect::<Vec<_>>()
                                        .join("\n");
                                    cx.write_to_clipboard(gpui::ClipboardItem::new_string(text));
                                }
                            })),
                    )
                },
            )
            .when(matches!(project.status, MavenStatus::Failed(_)), |bar| {
                bar.child(
                    Button::new("maven-retry", ui::t("Retry"))
                        .tab_index(0_isize)
                        .label_size(LabelSize::Small)
                        .disabled(!self.can_sync(cx))
                        .on_click(cx.listener(|this, _, window, cx| this.sync(window, cx))),
                )
            })
            .when(!compact && !runtime.is_empty(), |bar| {
                bar.child(
                    Label::new(runtime)
                        .size(LabelSize::Small)
                        .color(Color::Muted)
                        .truncate(),
                )
            })
            .tooltip(Tooltip::text(description))
    }

    fn content(&self, compact: bool, sidebar: bool, short: bool, cx: &Context<Self>) -> Div {
        let border = cx.theme().colors().border_variant;
        let target = self
            .module
            .clone()
            .unwrap_or_else(|| ui::t("Entire reactor").into());
        let project = self.current(cx);
        let scope = if let Some(project) = project {
            let name = project
                .directory
                .file_name()
                .unwrap_or_default()
                .to_string_lossy();
            if sidebar
                && let Some(module) = self
                    .module
                    .as_deref()
                    .and_then(|id| id.split_once(':').map(|(_, name)| name))
            {
                module.to_owned()
            } else {
                format!("{name} · {target}")
            }
        } else {
            target
        };
        let show_projects = project.is_some();
        v_flex()
            .size_full()
            .bg(cx.theme().colors().panel_background)
            .child(self.toolbar(compact, sidebar, cx))
            .when(
                sidebar
                    && !short
                    && show_projects
                    && !matches!(self.view, View::Analyzer | View::Console),
                |body| {
                    body.child(
                        div()
                            .debug_selector(|| "maven-project-tree".into())
                            .w_full()
                            .h(rems_from_px(26. * self.projects.len().min(7) as f32 + 7.))
                            .py(px(3.))
                            .max_h(relative(0.30))
                            .flex_shrink_0()
                            .border_t_1()
                            .border_color(border)
                            .child(self.project_list(cx)),
                    )
                },
            )
            .child(
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .border_t_1()
                    .border_color(border)
                    .when(!compact && show_projects, |body| {
                        body.child(
                            v_flex()
                                .debug_selector(|| "maven-project-column".into())
                                .w(relative(0.23))
                                .h_full()
                                .border_r_1()
                                .border_color(border)
                                .child(
                                    h_flex()
                                        .h_8()
                                        .w_full()
                                        .px_2()
                                        .gap_1()
                                        .flex_shrink_0()
                                        .border_b_1()
                                        .border_color(border)
                                        .child(
                                            Button::new("maven-show-tree", View::Projects.label())
                                                .label_size(LabelSize::Small)
                                                .tab_index(0_isize)
                                                .start_icon(
                                                    Icon::new(IconName::ListTree)
                                                        .size(IconSize::Small),
                                                )
                                                .tooltip(Tooltip::text(ui::t(
                                                    "Show Maven projects",
                                                )))
                                                .on_click(cx.listener(|this, _, window, cx| {
                                                    this.show(View::Projects, cx);
                                                    window.focus(&this.focus, cx);
                                                })),
                                        )
                                        .child(
                                            Label::new(
                                                navigation_roots(self.store.read(cx))
                                                    .count()
                                                    .to_string(),
                                            )
                                            .color(Color::Muted)
                                            .size(LabelSize::Small),
                                        ),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .min_h_0()
                                        .w_full()
                                        .child(self.project_list(cx)),
                                ),
                        )
                    })
                    .child(
                        v_flex()
                            .h_full()
                            .min_w_0()
                            .flex_1()
                            .when(project.is_some(), |body| {
                                body.child(
                                    h_flex()
                                        .h_8()
                                        .px_2()
                                        .gap_2()
                                        .w_full()
                                        .flex_shrink_0()
                                        .border_b_1()
                                        .border_color(border)
                                        .child(self.tabs(compact, cx))
                                        .child(
                                            h_flex()
                                                .id("maven-scope")
                                                .min_w_0()
                                                .flex_1()
                                                .justify_end()
                                                .child(
                                                    Label::new(scope.clone())
                                                        .size(LabelSize::Small)
                                                        .color(Color::Muted)
                                                        .truncate(),
                                                )
                                                .tooltip(Tooltip::text(scope)),
                                        )
                                        .when(self.module.is_some(), |bar| {
                                            bar.child(
                                                IconButton::new("maven-reactor", IconName::Close)
                                                    .aria_label(ui::t("Select entire reactor"))
                                                    .tooltip(Tooltip::text(ui::t(
                                                        "Select entire reactor",
                                                    )))
                                                    .disabled(self.busy(cx))
                                                    .tab_index(0_isize)
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        if !this.busy(cx) {
                                                            this.module = None;
                                                            this.rebuild_rows(cx);
                                                            cx.notify();
                                                        }
                                                    })),
                                            )
                                        }),
                                )
                            })
                            .child(
                                div()
                                    .flex_1()
                                    .min_h_0()
                                    .w_full()
                                    .overflow_hidden()
                                    .child(self.contents(sidebar, cx)),
                            ),
                    ),
            )
            .when_some(project, |panel, project| {
                panel.child(self.status(project, compact, cx))
            })
    }
}

impl Render for MavenPanel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let panel = cx.entity();
        div()
            .key_context("MavenPanel")
            .track_focus(&self.focus)
            .size_full()
            .overflow_hidden()
            .on_key_down(cx.listener(Self::key_down))
            .on_action(cx.listener(|this, _: &menu::Confirm, window, cx| {
                if this
                    .goals
                    .as_ref()
                    .is_some_and(|editor| editor.focus_handle(cx).is_focused(window))
                {
                    this.run(cx);
                    cx.stop_propagation();
                } else if this.view == View::Projects && this.focus.is_focused(window) {
                    this.tree_key("enter", window, cx);
                    cx.stop_propagation();
                } else {
                    cx.propagate();
                }
            }))
            .child(container_query(move |size, window, cx| {
                let compact = size.width < rems_from_px(920_f32).to_pixels(window.rem_size());
                panel.update(cx, |this, cx| {
                    let sidebar = compact
                        && (this.position(window, cx) != DockPosition::Bottom
                            || size.width < rems_from_px(420_f32).to_pixels(window.rem_size()));
                    let short = size.height < rems_from_px(320_f32).to_pixels(window.rem_size());
                    if this.view == View::Projects {
                        this.tree_view(size.width, window, cx)
                    } else {
                        this.content(compact, sidebar, short, cx)
                    }
                })
            }))
    }
}

impl EventEmitter<PanelEvent> for MavenPanel {}

impl Focusable for MavenPanel {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Panel for MavenPanel {
    fn persistent_name() -> &'static str {
        "MavenPanel"
    }
    fn panel_key() -> &'static str {
        Self::persistent_name()
    }
    fn position(&self, _: &Window, cx: &App) -> DockPosition {
        let tools = &WorkspaceSettings::get_global(cx).tool_windows;
        match tools.maven_dock {
            Some(position) => position.into(),
            None if tools.sidebars.unwrap_or(true) => DockPosition::Right,
            None => DockPosition::Bottom,
        }
    }
    fn position_is_valid(&self, _: DockPosition) -> bool {
        true
    }
    fn set_position(&mut self, position: DockPosition, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(app_state) = self.app_state.upgrade() {
            settings::update_settings_file(app_state.fs.clone(), cx, move |settings, _| {
                settings
                    .workspace
                    .tool_windows
                    .get_or_insert_default()
                    .maven_dock = Some(position.into());
            });
        }
    }
    fn default_size(&self, _: &Window, _: &App) -> Pixels {
        px(300.)
    }
    fn min_size(&self, window: &Window, cx: &App) -> Option<Pixels> {
        Some(if self.position(window, cx) == DockPosition::Bottom {
            px(180.)
        } else {
            rems_from_px(220_f32).to_pixels(window.rem_size())
        })
    }
    fn activation_priority(&self) -> u32 {
        6
    }
    fn icon(&self, _: &Window, cx: &App) -> Option<IconName> {
        let store = self.store.read(cx);
        (store.enabled() && store.roots().any(|root| root.is_workspace_project))
            .then_some(IconName::Maven)
    }
    fn icon_tooltip(&self, _: &Window, _: &App) -> Option<&'static str> {
        Some("Maven")
    }
    fn toggle_action(&self) -> Box<dyn Action> {
        Box::new(ToggleFocus)
    }

    fn set_active(&mut self, active: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.active = active;
        if !active {
            self.analyzer.clear_selection();
            self.clear_archive_filter(window, cx);
            return;
        }
        self.init_analyzer(window, cx);
        if self.view == View::Analyzer {
            self.rebuild_rows(cx);
        }
        if self.goals.is_none() {
            let goals = cx.new(|cx| {
                let mut editor = Editor::single_line(window, cx);
                editor.set_placeholder_text(ui::t("Maven goals, e.g. clean test"), window, cx);
                editor
            });
            cx.subscribe(&goals, |_, _, event, cx| {
                if matches!(event, EditorEvent::BufferEdited) {
                    cx.notify();
                }
            })
            .detach();
            self.goals = Some(goals);
        }
        self.refresh(window, cx);
        cx.notify();
    }
}
