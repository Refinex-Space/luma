mod structure;
mod testing;

use project::gradle::GradleStructure as Structure;

pub use editor::actions::ShowGradleProjects;
use gpui::{
    Entity, EventEmitter, FocusHandle, Focusable, FontWeight, KeyDownEvent, PromptButton,
    PromptLevel, ScrollHandle, ScrollStrategy, Task, UniformListScrollHandle, WeakEntity, canvas,
    uniform_list,
};
use project::{
    Event, Project,
    gradle::{GradleImport, GradleProject, GradleTestReport, GradleTestTarget, Module, TestTask},
    trusted_worktrees::{TrustedWorktrees, TrustedWorktreesEvent},
};
use std::{
    collections::BTreeMap,
    ops::Range,
    path::{Path, PathBuf},
    sync::Arc,
};
use testing::TestBrowser;
use ui::{
    ContextMenu, ListItem, PopoverMenu, PopoverMenuHandle, Tooltip, WithScrollbar, prelude::*,
};
use ui_input::{ErasedEditorEvent, InputField};
use util::ResultExt as _;
use workspace::{Item, Workspace};

pub(super) fn register(workspace: &mut Workspace, _: &mut Context<Workspace>) {
    workspace.register_action(|workspace, _: &ShowGradleProjects, window, cx| {
        if let Some(item) = workspace.active_item_as::<GradleView>(cx) {
            item.focus_handle(cx).focus(window, cx);
            return;
        }
        let anchor = active_anchor(workspace, cx);
        let item = if let Some(item) = workspace.item_of_type::<GradleView>(cx) {
            workspace.activate_item(&item, true, true, window, cx);
            item
        } else {
            let owner = cx.weak_entity();
            let project = workspace.project().clone();
            let item = cx.new(|cx| GradleView::new(owner, project, window, cx));
            workspace.add_item_to_active_pane(Box::new(item.clone()), None, true, window, cx);
            item
        };
        item.update(cx, |view, cx| view.show(anchor, window, cx));
    });
}

fn active_anchor(workspace: &Workspace, cx: &App) -> Option<PathBuf> {
    let project = workspace.project().read(cx);
    if let Some(path) = workspace
        .active_item(cx)
        .and_then(|item| item.project_path(cx))
    {
        let entry = project.entry_for_path(&path, cx)?;
        return (!entry.is_private)
            .then(|| project.absolute_path(&path, cx))
            .flatten();
    }
    let mut trees = project.visible_worktrees(cx);
    let root = trees.next()?.read(cx).abs_path();
    trees.next().is_none().then(|| root.to_path_buf())
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Section {
    All,
    Build,
    Modules,
    Sources,
    Catalogs,
    Dependencies,
    Tasks,
    Tests,
}

const SECTIONS: [Section; 8] = [
    Section::All,
    Section::Build,
    Section::Modules,
    Section::Sources,
    Section::Catalogs,
    Section::Dependencies,
    Section::Tasks,
    Section::Tests,
];

impl Section {
    fn label(self) -> &'static str {
        match self {
            Self::All => ui::t("All"),
            Self::Build => ui::t("Build configuration"),
            Self::Modules => ui::t("Modules"),
            Self::Sources => ui::t("Source sets"),
            Self::Catalogs => ui::t("Version catalogs"),
            Self::Dependencies => ui::t("Dependencies"),
            Self::Tasks => ui::t("Tasks"),
            Self::Tests => ui::t("Gradle tests"),
        }
    }

    fn icon(self) -> IconName {
        match self {
            Self::All => IconName::ListTree,
            Self::Build => IconName::Settings,
            Self::Modules => IconName::Folder,
            Self::Sources => IconName::Code,
            Self::Catalogs => IconName::FileCode,
            Self::Dependencies => IconName::Link,
            Self::Tasks => IconName::PlayOutlined,
            Self::Tests => IconName::Check,
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
enum Target {
    Module(usize),
    File(PathBuf),
    Task(String),
    Suite(usize),
    Test(usize),
    Case(usize),
}

impl Target {
    fn label(&self) -> &'static str {
        match self {
            Self::Module(_) => ui::t("Show module"),
            Self::File(_) => ui::t("Open file"),
            Self::Task(_) => ui::t("Run task"),
            Self::Suite(_) => ui::t("Choose tests"),
            Self::Test(_) => ui::t("Run tests"),
            Self::Case(_) => ui::t("Open source"),
        }
    }

    fn icon(&self) -> IconName {
        match self {
            Self::Module(_) => IconName::FolderOpen,
            Self::File(_) => IconName::ArrowUpRight,
            Self::Task(_) => IconName::PlayFilled,
            Self::Suite(_) => IconName::ListTree,
            Self::Test(_) => IconName::PlayFilled,
            Self::Case(_) => IconName::ArrowUpRight,
        }
    }
}

struct Row {
    section: Section,
    module: Option<usize>,
    title: String,
    subtitle: SharedString,
    detail: SharedString,
    target: Option<Target>,
    warning: bool,
}

impl Row {
    fn build_file(model: &GradleProject, module: Option<usize>, path: &Path) -> Self {
        let relative = path.strip_prefix(&model.root).unwrap_or(path);
        Self {
            section: Section::Build,
            module,
            title: relative.display().to_string(),
            subtitle: module
                .and_then(|index| model.modules.get(index))
                .map_or_else(
                    || model.root.display().to_string(),
                    |module| module_label(module).to_owned(),
                )
                .into(),
            detail: path.display().to_string().into(),
            target: Some(Target::File(path.to_owned())),
            warning: false,
        }
    }

    fn matches(&self, query: &str) -> bool {
        query.is_empty()
            || self.title.to_lowercase().contains(query)
            || self.subtitle.to_lowercase().contains(query)
            || self.detail.to_lowercase().contains(query)
    }
}

fn paths(label: &str, paths: &[PathBuf]) -> Option<String> {
    (!paths.is_empty()).then(|| {
        let entries = paths
            .iter()
            .map(|path| path.display().to_string())
            .collect::<Vec<_>>();
        format!("{label}\n{}", entries.join("\n"))
    })
}

fn module_label(module: &Module) -> &str {
    if module.path == ":" {
        &module.name
    } else {
        &module.path
    }
}

fn build_rows(model: &GradleProject) -> Vec<Row> {
    let configured_path = |path: &Option<PathBuf>| {
        path.as_ref()
            .map(|path| path.display().to_string())
            .unwrap_or_else(|| ui::t("Not configured").to_owned())
    };
    let mut rows = vec![Row {
        section: Section::Build,
        module: None,
        title: format!(
            "Gradle {} · {}",
            model.gradle_version,
            if model.wrapper {
                "Wrapper"
            } else {
                ui::t("Local installation")
            }
        ),
        subtitle: format!(
            "{} {} · {}",
            ui::t("Gradle JVM"),
            model.jvm_version,
            model.jvm_home.display()
        )
        .into(),
        detail: format!(
            "{} {}\n{}\n{} · {}\n{} · {}\n{} · {}",
            ui::t("Gradle JVM"),
            model.jvm_version,
            model.jvm_home.display(),
            ui::t("Gradle launcher JDK"),
            configured_path(&model.launcher_jdk),
            ui::t("Project JDK"),
            configured_path(&model.project_sdk),
            ui::t("Executable"),
            model.executable.display()
        )
        .into(),
        target: None,
        warning: false,
    }];
    let module_ids: BTreeMap<_, _> = model
        .modules
        .iter()
        .enumerate()
        .map(|(index, module)| (module.path.as_str(), index))
        .collect();
    if let Some(path) = &model.settings_file {
        rows.push(Row::build_file(model, None, path));
    }
    for build in &model.included_builds {
        if let Some(file) = &build.settings_file {
            rows.push(Row::build_file(
                model,
                module_ids.get(build.path.as_str()).copied(),
                file,
            ));
        }
    }
    for path in &model.catalog_files {
        let owner = path
            .parent()
            .and_then(Path::parent)
            .and_then(|directory| model.module_for_directory(directory))
            .filter(|module| module.build_path != ":")
            .and_then(|module| module_ids.get(module.path.as_str()))
            .copied();
        rows.push(Row::build_file(model, owner, path));
    }
    for (index, module) in model.modules.iter().enumerate() {
        let name = module_label(module);
        let id = Some(index);
        let directory: SharedString = module.directory.display().to_string().into();
        let build = if model.included_builds.is_empty() {
            String::new()
        } else {
            format!(
                "\n{}  {}\n{}  {}",
                ui::t("Build path"),
                module.build_path,
                ui::t("Build root"),
                model
                    .build_directory(module)
                    .unwrap_or(&model.root)
                    .display()
            )
        };
        rows.push(Row {
            section: Section::Modules,
            module: id,
            title: name.to_owned(),
            subtitle: directory.clone(),
            detail: format!(
                "{} · {}\n{}{build}\n{} {}  ·  {} {}",
                module.path,
                module.name,
                module.directory.display(),
                ui::t("Source sets"),
                module.source_sets.len(),
                ui::t("Tasks"),
                module.tasks.len()
            )
            .into(),
            target: Some(Target::Module(index)),
            warning: module.incomplete,
        });
        if let Some(path) = &module.build_file {
            rows.push(Row::build_file(model, id, path));
        }
        for source in &module.source_sets {
            let mut compiler = ui::t("Java toolchain").to_owned();
            if let Some(version) = source.compiler_version {
                compiler.push_str(&format!(" {version}"));
            } else {
                compiler.push_str(&format!(" · {}", ui::t("Unavailable")));
            }
            if let Some(release) = source.release {
                compiler.push_str(&format!(" · --release {release}"));
            }
            let details = [
                Some(compiler.clone()),
                source
                    .compiler_home
                    .as_ref()
                    .map(|path| path.display().to_string()),
                paths(ui::t("Java sources"), &source.java),
                paths(ui::t("Resources"), &source.resources),
                paths(ui::t("Class output"), &source.classes),
            ]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join("\n");
            let test = if source.test {
                format!(" · {}", ui::t("Test"))
            } else {
                String::new()
            };
            rows.push(Row {
                section: Section::Sources,
                module: id,
                title: format!("{name} · {}{test}", source.name),
                subtitle: compiler.into(),
                detail: details.into(),
                target: None,
                warning: source.compiler_home.is_none(),
            });
        }
        for entry in &module.catalogs {
            // Different catalog namespaces can share the same normalized alias.
            let (kind, prefix) = match entry.kind.as_str() {
                "library" => (ui::t("Library"), ""),
                "version" => (ui::t("Version"), "versions."),
                "plugin" => (ui::t("Plugin"), "plugins."),
                "bundle" => (ui::t("Bundle"), "bundles."),
                kind => (kind, ""),
            };
            let value = entry
                .value
                .iter()
                .chain(&entry.version)
                .chain(&entry.members)
                .map(String::as_str)
                .collect::<Vec<_>>()
                .join(" · ");
            rows.push(Row {
                section: Section::Catalogs,
                module: id,
                title: format!("{}.{prefix}{}", entry.catalog, entry.alias),
                subtitle: format!("{name} · {kind} · {value}").into(),
                detail: format!("{name} · {kind}\n{value}").into(),
                target: None,
                warning: false,
            });
        }
        for dependency in &module.dependencies {
            let selected = dependency.selected.as_deref().unwrap_or_else(|| {
                if dependency.unresolved {
                    ui::t("Unresolved")
                } else {
                    ui::t("Unavailable")
                }
            });
            let title = if selected == dependency.requested {
                selected.to_owned()
            } else if let Some((requested_module, _)) = dependency.requested.rsplit_once(':')
                && let Some((selected_module, version)) = selected.rsplit_once(':')
                && requested_module == selected_module
                && !requested_module.starts_with(':')
                && requested_module.contains(':')
                && !version.is_empty()
            {
                format!("{} → {version}", dependency.requested)
            } else {
                format!("{} → {selected}", dependency.requested)
            };
            let relation = if dependency.direct {
                ui::t("Direct dependency")
            } else {
                ui::t("Transitive dependency")
            };
            let mut context = vec![name, &dependency.configuration, relation];
            if !dependency.source_set.is_empty() {
                context.push(&dependency.source_set);
            }
            context.push(&dependency.scope);
            if dependency.test {
                context.push(ui::t("Test"));
            }
            let mut detail = context.join(" · ");
            if let Some(from) = &dependency.from {
                detail.push_str(&format!("\n{from} → {}", dependency.requested));
            } else if dependency.requested != selected {
                detail.push_str(&format!("\n{}", dependency.requested));
            }
            if dependency.requested != selected {
                detail.push_str(&format!(" → {selected}"));
            }
            if let Some(reason) = &dependency.reason {
                detail.push_str(&format!("\n{} · {reason}", ui::t("Selection reason")));
            }
            rows.push(Row {
                section: Section::Dependencies,
                module: id,
                title,
                subtitle: format!("{name} · {} · {relation}", dependency.configuration).into(),
                detail: detail.into(),
                target: dependency
                    .project
                    .as_deref()
                    .and_then(|path| module_ids.get(path))
                    .copied()
                    .map(Target::Module),
                warning: dependency.unresolved || dependency.selected.is_none(),
            });
        }
        // A module can contribute thousands of tasks that share one long absolute path.
        let task_label: SharedString = format!("{name} · {}", ui::t("Gradle task")).into();
        for task in &module.tasks {
            rows.push(Row {
                section: Section::Tasks,
                module: id,
                title: task.clone(),
                subtitle: task_label.clone(),
                detail: directory.clone(),
                target: Some(Target::Task(task.clone())),
                warning: false,
            });
        }
    }
    for (index, task) in model.test_tasks.iter().enumerate() {
        let module = task.module().and_then(|name| module_ids.get(name)).copied();
        rows.push(Row {
            section: Section::Tests,
            module,
            title: task.task.clone(),
            subtitle: format!("{} · {}", ui::t("Source sets"), task.source_set).into(),
            detail: format!(
                "{} · {}\n{}",
                ui::t("Gradle task"),
                task.task,
                module
                    .and_then(|index| model.modules.get(index))
                    .map_or(model.root.as_path(), |module| module.directory.as_path())
                    .display()
            )
            .into(),
            target: Some(Target::Suite(index)),
            warning: false,
        });
    }
    rows.sort_by_key(|row| row.section);
    rows
}

enum Approval {
    Import(PathBuf, Arc<GradleImport>),
    Run(Arc<GradleProject>, String),
    Test(GradleTestTarget),
}

enum Outcome {
    Prepared(PathBuf, Arc<GradleImport>),
    Approved(Approval),
    Cancelled,
    Loaded(Arc<GradleProject>, Arc<Vec<Row>>),
    Candidates(PathBuf, Vec<Structure>),
    Browsing(Arc<Vec<Row>>),
    Opened(project::Location),
    Finished(String),
    Tests(Arc<GradleProject>, TestBrowser),
}

#[derive(Clone, Copy)]
enum Operation {
    Preparing,
    Consent,
    Importing,
    Loading,
    Opening,
    Running,
    Cancelling,
}

impl Operation {
    fn cancellable(self) -> bool {
        matches!(self, Self::Preparing | Self::Importing | Self::Running)
    }

    fn label(self) -> &'static str {
        match self {
            Self::Preparing => ui::t("Locating Gradle build…"),
            Self::Consent => ui::t("Waiting for confirmation…"),
            Self::Importing => ui::t("Importing from Gradle…"),
            Self::Loading => ui::t("Loading Gradle project…"),
            Self::Opening => ui::t("Opening source…"),
            Self::Running => ui::t("Running Gradle task…"),
            Self::Cancelling => ui::t("Cancelling…"),
        }
    }
}

struct GradleView {
    workspace: WeakEntity<Workspace>,
    project: Entity<Project>,
    anchor: Option<PathBuf>,
    owners: Vec<Structure>,
    model: Option<Structure>,
    rows: Arc<Vec<Row>>,
    tests: Option<TestBrowser>,
    section: Section,
    module: Option<usize>,
    build: Option<String>,
    build_menu: PopoverMenuHandle<ContextMenu>,
    counts: BTreeMap<Section, usize>,
    matches: Vec<usize>,
    selected: Option<usize>,
    focus: FocusHandle,
    search: Entity<InputField>,
    list_scroll: UniformListScrollHandle,
    detail_scroll: ScrollHandle,
    compact: bool,
    pending: Option<(Operation, Task<()>)>,
    searching: Option<Task<()>>,
    message: Option<(String, Color)>,
}

impl GradleView {
    fn new(
        workspace: WeakEntity<Workspace>,
        project: Entity<Project>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let search = cx.new(|cx| {
            InputField::new(window, cx, ui::t("Search Gradle project…"))
                .start_icon(IconName::MagnifyingGlass)
                .tab_index(0)
        });
        let view = cx.weak_entity();
        search
            .read(cx)
            .editor()
            .clone()
            .subscribe(
                Box::new(move |event, _, cx| {
                    if event == ErasedEditorEvent::BufferEdited {
                        view.update(cx, |view, cx| view.filter(cx)).log_err();
                    }
                }),
                window,
                cx,
            )
            .detach();

        cx.observe(&project, |view, _, cx| {
            if view.model.is_some() && view.visible(cx).is_none()
                || view.owners.iter().any(|model| !view.valid(model, cx))
            {
                view.invalidate(cx);
            }
        })
        .detach();
        cx.observe_global::<settings::SettingsStore>(|view, cx| {
            if view.model.iter().chain(&view.owners).any(|model| {
                matches!(model, Structure::Saved(data) if !data.build.visibility_current(cx))
            }) {
                view.invalidate(cx);
            }
        })
        .detach();
        cx.subscribe(&project, |view, _, event, cx| {
            if matches!(
                event,
                Event::Closed
                    | Event::RemoteIdChanged(_)
                    | Event::WorktreeRemoved(_)
                    | Event::WorktreePathsChanged { .. }
            ) {
                view.clear();
                view.anchor = None;
                cx.notify();
            } else if view.model.iter().chain(&view.owners).any(|model| {
                matches!(model, Structure::Saved(data) if data.invalidated(event, view.project.read(cx), cx))
            }) {
                view.invalidate(cx);
            } else if view.tests.is_some()
                && matches!(
                    event,
                    Event::BufferEdited { .. } | Event::WorktreeUpdatedEntries(..)
                )
            {
                cx.notify();
            }
        })
        .detach();
        if let Some(trust) = TrustedWorktrees::try_get_global(cx) {
            let store = project.read(cx).worktree_store().downgrade();
            cx.subscribe(&trust, move |view, _, event, cx| match event {
                TrustedWorktreesEvent::Restricted(changed, _) if *changed == store => {
                    view.clear();
                    view.anchor = None;
                    cx.notify();
                }
                TrustedWorktreesEvent::Trusted(changed, _) if *changed == store => cx.notify(),
                _ => {}
            })
            .detach();
        }
        Self {
            workspace,
            project,
            anchor: None,
            owners: Vec::new(),
            model: None,
            rows: Arc::default(),
            tests: None,
            section: Section::All,
            module: None,
            build: None,
            build_menu: PopoverMenuHandle::default(),
            counts: BTreeMap::new(),
            matches: Vec::new(),
            selected: None,
            focus: cx.focus_handle().tab_index(0).tab_stop(true),
            search,
            list_scroll: UniformListScrollHandle::new(),
            detail_scroll: ScrollHandle::new(),
            compact: false,
            pending: None,
            searching: None,
            message: None,
        }
    }

    fn allowed(&self, cx: &App) -> bool {
        let project = self.project.read(cx);
        project.is_local()
            && !project.is_shared()
            && !TrustedWorktrees::has_restricted_worktrees(&project.worktree_store(), cx)
    }

    fn valid(&self, structure: &Structure, cx: &App) -> bool {
        match structure {
            Structure::Live(model) => self.project.read(cx).gradle_is_current(model, cx),
            Structure::Saved(data) => data.build.visibility_current(cx),
        }
    }

    fn visible(&self, cx: &App) -> Option<&Structure> {
        self.model
            .as_ref()
            .filter(|model| self.allowed(cx) && self.valid(model, cx))
    }

    fn current(&self, cx: &App) -> Option<&Arc<GradleProject>> {
        match self.visible(cx)? {
            Structure::Live(model) => Some(model),
            Structure::Saved(_) => None,
        }
    }

    fn sections(&self) -> &'static [Section] {
        if matches!(self.model, Some(Structure::Saved(_))) {
            &[
                Section::All,
                Section::Modules,
                Section::Sources,
                Section::Dependencies,
            ]
        } else {
            &SECTIONS
        }
    }

    fn clear(&mut self) {
        self.model = None;
        self.owners.clear();
        self.rows = Arc::default();
        self.tests = None;
        self.section = Section::All;
        self.module = None;
        self.build = None;
        self.selected = None;
        self.counts.clear();
        self.matches.clear();
        self.pending = None;
        self.searching = None;
        self.message = None;
    }

    fn invalidate(&mut self, cx: &mut Context<Self>) {
        self.clear();
        if self.allowed(cx) {
            self.message = Some((
                ui::t("The Gradle project changed. Refresh to continue.").to_owned(),
                Color::Warning,
            ));
        } else {
            self.anchor = None;
        }
        cx.notify();
    }

    fn show(&mut self, anchor: Option<PathBuf>, window: &mut Window, cx: &mut Context<Self>) {
        if self.pending.is_some() {
            return;
        }
        self.focus.focus(window, cx);
        let anchor = anchor.filter(|_| self.allowed(cx));
        // A replacement can be installed in the same GPUI update. Drop the
        // obsolete handle before its observer can cancel the new lookup.
        if anchor.is_none() || self.visible(cx).is_none() {
            self.clear();
            self.clear_search(window, cx);
            self.anchor = None;
        }
        if let Some(anchor) = anchor {
            let candidates = self.project.update(cx, |project, cx| {
                project.gradle_navigation_roots(anchor.clone(), cx)
            });
            self.start(
                Operation::Preparing,
                async move { Ok(Outcome::Candidates(anchor, candidates.await)) },
                window,
                cx,
            );
        }
        cx.notify();
    }

    fn open_owner(&mut self, structure: &Structure, window: &mut Window, cx: &mut Context<Self>) {
        if !self.owners.iter().any(|owner| owner.same(structure))
            || !self.allowed(cx)
            || !self.valid(structure, cx)
        {
            return self.invalidate(cx);
        }
        if let Structure::Live(model) = structure
            && !self.anchor.as_deref().is_some_and(|path| {
                self.project
                    .read(cx)
                    .gradle_projects_for_path(path)
                    .into_iter()
                    .any(|candidate| Arc::ptr_eq(candidate, model))
            })
        {
            return self.invalidate(cx);
        }
        self.clear();
        self.anchor = Some(structure.root().to_owned());
        self.focus.focus(window, cx);
        match structure {
            Structure::Live(model) => self.load(
                Operation::Loading,
                Task::ready(Ok(model.clone())),
                window,
                cx,
            ),
            Structure::Saved(data) => {
                self.model = Some(structure.clone());
                let data = data.clone();
                let rows = cx.background_spawn(async move {
                    Arc::new(structure::saved_rows(&data.build.snapshot))
                });
                self.start(
                    Operation::Loading,
                    async move { Ok(Outcome::Browsing(rows.await)) },
                    window,
                    cx,
                );
            }
        }
    }

    fn start(
        &mut self,
        operation: Operation,
        work: impl Future<Output = anyhow::Result<Outcome>> + 'static,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.message = None;
        let task = cx.spawn_in(window, async move |view, cx| {
            let result = work.await;
            cx.update(|window, cx| {
                let target = view
                    .update(cx, |view, cx| view.finish(result, window, cx))
                    .log_err()
                    .flatten();
                // Opening the editor synchronously deactivates this item.
                if let Some((workspace, location)) = target {
                    super::jvm::navigate(workspace, location, window, cx);
                }
            })
            .log_err();
        });
        self.pending = Some((operation, task));
        cx.notify();
    }

    fn finish(
        &mut self,
        result: anyhow::Result<Outcome>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<(Entity<Workspace>, project::Location)> {
        self.pending = None;
        cx.notify();
        if !self.allowed(cx) {
            self.clear();
            self.anchor = None;
            return None;
        }
        match result {
            Ok(Outcome::Prepared(anchor, request)) => {
                self.prompt_import(anchor, request, window, cx);
            }
            Ok(Outcome::Cancelled) => {}
            Ok(Outcome::Tests(model, page)) => {
                if self
                    .current(cx)
                    .is_some_and(|current| Arc::ptr_eq(current, &model))
                    && self.section == Section::Tests
                {
                    self.show_tests(page, window, cx);
                } else {
                    self.invalidate(cx);
                }
            }
            Ok(Outcome::Approved(approval)) => self.execute(approval, window, cx),
            Ok(Outcome::Candidates(anchor, owners)) => {
                // Re-entering from a test result's source should preserve the
                // selected result and filter unless the build actually changed.
                if let [only] = owners.as_slice()
                    && self.visible(cx).is_some_and(|current| current.same(only))
                {
                    return None;
                }
                self.clear();
                self.clear_search(window, cx);
                self.anchor = Some(anchor);
                self.owners = owners;
                match self.owners.as_slice() {
                    [] => self.confirm_import(window, cx),
                    [only] => self.open_owner(&only.clone(), window, cx),
                    _ => cx.notify(),
                }
            }
            Ok(Outcome::Browsing(rows)) => {
                if matches!(self.visible(cx), Some(Structure::Saved(_))) {
                    self.rows = rows;
                    self.filter(cx);
                }
            }
            Ok(Outcome::Loaded(model, rows)) => {
                if !self.project.read(cx).gradle_is_current(&model, cx) {
                    self.invalidate(cx);
                    return None;
                }
                self.anchor = Some(model.root.clone());
                self.model = Some(Structure::Live(model));
                self.rows = rows;
                self.filter(cx);
            }
            Ok(Outcome::Opened(location)) => {
                if self.current(cx).is_some() {
                    return Some((self.workspace.upgrade()?, location));
                }
                self.invalidate(cx);
            }
            Ok(Outcome::Finished(task)) => {
                self.message = Some((
                    format!("{} · {task}", ui::t("Gradle task completed")),
                    Color::Success,
                ));
            }
            Err(error) => self.message = Some((error.to_string(), Color::Error)),
        }
        None
    }

    fn confirm_import(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.pending.is_some() || !self.allowed(cx) {
            return;
        }
        let Some(anchor) = self.anchor.clone() else {
            return;
        };
        self.focus.focus(window, cx);
        let request = self.project.update(cx, |project, cx| {
            project.prepare_gradle_import(anchor.clone(), cx)
        });
        self.start(
            Operation::Preparing,
            async move { Ok(Outcome::Prepared(anchor, request.await?)) },
            window,
            cx,
        );
    }

    fn prompt_import(
        &mut self,
        anchor: PathBuf,
        request: Arc<GradleImport>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.anchor.as_ref() != Some(&anchor) {
            return;
        }
        let launcher = if request.wrapper {
            ui::t("Gradle Wrapper")
        } else {
            ui::t("Local installation")
        };
        let warning = ui::t(
            "Gradle runs project code locally. Dependencies resolve with --offline, but the Wrapper may download Gradle.",
        );
        let detail = format!(
            "{} · {}\n{launcher} · {}\n\n{warning}",
            ui::t("Build root"),
            request.root.display(),
            request.executable.display()
        );
        self.confirm(
            Approval::Import(anchor, request),
            ui::t("Import Gradle project?"),
            detail,
            window,
            cx,
        );
    }

    fn cancel(&mut self, cx: &mut Context<Self>) {
        let Some((operation, _)) = &mut self.pending else {
            return;
        };
        match operation {
            Operation::Preparing => self.pending = None,
            Operation::Importing | Operation::Running => {
                if let Some(anchor) = self.anchor.as_deref()
                    && self
                        .project
                        .update(cx, |project, cx| project.cancel_gradle(anchor, cx))
                {
                    // Keep polling until the runner has stopped and reported the outcome.
                    *operation = Operation::Cancelling;
                }
            }
            _ => return,
        }
        cx.notify();
    }

    fn confirm(
        &mut self,
        approval: Approval,
        title: &'static str,
        detail: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.pending.is_some() || !self.allowed(cx) {
            return;
        }
        let answer = window.prompt(
            PromptLevel::Warning,
            title,
            Some(&detail),
            &[
                PromptButton::cancel(ui::t("Cancel")),
                PromptButton::new(ui::t("Allow once")),
            ],
            cx,
        );
        self.start(
            Operation::Consent,
            async move {
                Ok(if answer.await == Ok(1) {
                    Outcome::Approved(approval)
                } else {
                    Outcome::Cancelled
                })
            },
            window,
            cx,
        );
    }

    fn execute(&mut self, approval: Approval, window: &mut Window, cx: &mut Context<Self>) {
        match approval {
            Approval::Test(target) => self.execute_test(target, window, cx),
            Approval::Import(anchor, request) if self.anchor.as_ref() == Some(&anchor) => {
                self.clear();
                self.anchor = Some(request.root.clone());
                self.clear_search(window, cx);
                let request = self.project.update(cx, |project, cx| {
                    project.import_prepared_gradle(request, cx)
                });
                self.load(Operation::Importing, request, window, cx);
            }
            Approval::Run(model, task)
                if self
                    .current(cx)
                    .is_some_and(|current| Arc::ptr_eq(current, &model))
                    && matches!(self.target(), Some(Target::Task(selected)) if selected == &task) =>
            {
                let request = self.project.update(cx, |project, cx| {
                    project.run_gradle_task(model, task.clone(), cx)
                });
                self.start(
                    Operation::Running,
                    async move {
                        request.await?;
                        Ok(Outcome::Finished(task))
                    },
                    window,
                    cx,
                );
            }
            _ => self.invalidate(cx),
        }
    }

    fn load(
        &mut self,
        operation: Operation,
        request: Task<anyhow::Result<Arc<GradleProject>>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let executor = cx.background_executor().clone();
        self.start(
            operation,
            async move {
                let model = request.await?;
                let rows = executor
                    .spawn({
                        let model = model.clone();
                        async move { Arc::new(build_rows(&model)) }
                    })
                    .await;
                Ok(Outcome::Loaded(model, rows))
            },
            window,
            cx,
        );
    }

    fn target(&self) -> Option<&Target> {
        self.active_rows()
            .get(*self.matches.get(self.selected?)?)?
            .target
            .as_ref()
    }

    fn activate(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.pending.is_some() || self.searching.is_some() {
            return;
        }
        if let Some(Structure::Saved(data)) = self.visible(cx) {
            if let Some(Target::Module(index)) = self.target().cloned()
                && data.build.snapshot.modules.get(index).is_some()
            {
                self.scope(Some(index), window, cx);
            }
            return;
        }
        let Some(model) = self.current(cx).cloned() else {
            return;
        };
        match self.target().cloned() {
            Some(Target::Suite(index)) => {
                if let Some(task) = model.test_tasks.get(index) {
                    self.discover_tests(task.clone(), window, cx);
                }
            }
            Some(Target::Test(_)) => self.confirm_test(window, cx),
            Some(Target::Case(index)) => self.open_test(index, window, cx),
            Some(Target::Task(task)) => {
                let Some(owner) = model.task_module(&task) else {
                    return;
                };
                let detail = format!(
                    "{task}\n{}  {}\n{}  {}\n{}\n\n{}",
                    ui::t("Module"),
                    owner.directory.display(),
                    ui::t("Build root"),
                    model.root.display(),
                    model.executable.display(),
                    ui::t(
                        "This task and its dependencies can run project code and modify files. Gradle uses --offline, but the Wrapper may download Gradle."
                    )
                );
                self.confirm(
                    Approval::Run(model, task),
                    ui::t("Run Gradle task?"),
                    detail,
                    window,
                    cx,
                );
            }
            Some(Target::Module(module)) => self.scope(Some(module), window, cx),
            Some(Target::File(path)) => {
                let request = self
                    .project
                    .update(cx, |project, cx| project.open_gradle_file(model, path, cx));
                self.start(
                    Operation::Opening,
                    async move { request.await.map(Outcome::Opened) },
                    window,
                    cx,
                );
            }
            None => {}
        }
    }
}

impl GradleView {
    fn clear_search(&self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.search.read(cx).text(cx).is_empty() {
            self.search.read(cx).editor().clone().clear(window, cx);
        }
    }

    fn filter(&mut self, cx: &mut Context<Self>) {
        self.searching = None;
        self.matches.clear();
        self.selected = None;
        self.list_scroll.scroll_to_item(0, ScrollStrategy::Top);
        self.detail_scroll.set_offset(Default::default());
        cx.notify();
        let Some(model) = self.visible(cx).cloned() else {
            return;
        };
        let build = self.build.clone();
        let base = self.rows.clone();
        let rows = self.active_rows().clone();
        let section = self.section;
        let module = self.module;
        let query = self.search.read(cx).text(cx).trim().to_lowercase();
        let search = cx.background_spawn(async move {
            let mut counts = BTreeMap::new();
            let mut matches = Vec::new();
            let includes = |row: &Row| {
                if let Some(selected) = module {
                    return row.module == Some(selected);
                }
                build.as_deref().is_none_or(|path| {
                    row.module
                        .and_then(|index| model.module(index))
                        .map_or(":", |(_, build)| build)
                        == path
                })
            };
            for row in base.iter() {
                if !includes(row) {
                    continue;
                }
                if row.section != Section::Tests {
                    *counts.entry(Section::All).or_default() += 1;
                }
                *counts.entry(row.section).or_default() += 1;
            }
            let nested = !Arc::ptr_eq(&rows, &base);
            if nested {
                counts.insert(Section::Tests, rows.len());
            }
            for (index, row) in rows.iter().enumerate() {
                if !nested && !includes(row) {
                    continue;
                }
                if (row.section == section
                    || (section == Section::All && row.section != Section::Tests))
                    && row.matches(&query)
                {
                    matches.push(index);
                }
            }
            (rows, counts, matches)
        });
        self.searching = Some(cx.spawn(async move |view, cx| {
            let (rows, counts, matches) = search.await;
            view.update(cx, |view, cx| {
                view.searching = None;
                if !Arc::ptr_eq(&rows, view.active_rows()) || view.visible(cx).is_none() {
                    return;
                }
                view.counts = counts;
                // A search result is never consent to run the first matching task.
                view.selected = matches
                    .first()
                    .and_then(|index| rows.get(*index))
                    .filter(|row| !matches!(row.section, Section::Tasks | Section::Tests))
                    .map(|_| 0);
                view.matches = matches;
                cx.notify();
            })
            .log_err();
        }));
    }

    fn count(&self, section: Section) -> usize {
        self.counts.get(&section).copied().unwrap_or_default()
    }

    fn scope(&mut self, module: Option<usize>, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(index) = module
            && let Some((_, owner)) = self.visible(cx).and_then(|data| data.module(index))
            && self
                .build
                .as_deref()
                .is_some_and(|selected| selected != owner)
        {
            self.build = Some(owner.to_owned());
        }
        self.module = module;
        self.clear_search(window, cx);
        self.choose(Section::All, window, cx);
    }

    fn choose(&mut self, section: Section, window: &mut Window, cx: &mut Context<Self>) {
        self.focus.focus(window, cx);
        self.tests = None;
        self.section = section;
        self.filter(cx);
    }

    fn select(&mut self, position: usize, cx: &mut Context<Self>) {
        if position < self.matches.len() {
            self.selected = Some(position);
            self.detail_scroll.set_offset(Default::default());
            self.list_scroll
                .scroll_to_item(position, ScrollStrategy::Nearest);
            cx.notify();
        }
    }

    fn key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if self.build_menu.is_deployed() {
            return;
        }
        let modifiers = event.keystroke.modifiers;
        if event.keystroke.key == "tab"
            && !modifiers.alt
            && !modifiers.control
            && !modifiers.platform
        {
            if modifiers.shift {
                window.focus_prev(cx);
            } else {
                window.focus_next(cx);
            }
            window.prevent_default();
            cx.stop_propagation();
            return;
        }
        if !modifiers.modified() {
            self.navigate(&event.keystroke.key, window, cx);
        }
    }

    fn navigate(&mut self, key: &str, window: &mut Window, cx: &mut Context<Self>) {
        if key == "escape"
            && self
                .pending
                .as_ref()
                .is_some_and(|(operation, _)| operation.cancellable())
        {
            self.cancel(cx);
            cx.stop_propagation();
            return;
        }
        let root = self.focus.is_focused(window);
        if self.pending.is_some()
            || self.visible(cx).is_none()
            || !(root || self.search.focus_handle(cx).contains_focused(window, cx))
        {
            return;
        }
        match key {
            "/" if root => self.search.focus_handle(cx).focus(window, cx),
            "escape" if !self.search.read(cx).text(cx).is_empty() => self.clear_search(window, cx),
            "escape" if !root => self.focus.focus(window, cx),
            "escape" if self.tests.is_some() => self.tests_back(window, cx),
            "escape" if self.module.is_some() => self.scope(None, window, cx),
            "escape" if self.build.is_some() => self.select_build(None, window, cx),
            "left" | "right" if root => {
                let Some(index) = self
                    .sections()
                    .iter()
                    .position(|section| *section == self.section)
                else {
                    return;
                };
                let next = if key == "left" {
                    index.saturating_sub(1)
                } else {
                    index + 1
                };
                if let Some(section) = self.sections().get(next) {
                    self.choose(*section, window, cx);
                }
            }
            "up" => self.select(self.selected.unwrap_or_default().saturating_sub(1), cx),
            "down" => self.select(self.selected.map_or(0, |index| index + 1), cx),
            "home" if root => self.select(0, cx),
            "end" if root => self.select(self.matches.len().saturating_sub(1), cx),
            "enter" => self.activate(window, cx),
            _ => return,
        }
        cx.stop_propagation();
    }
}

fn muted(label: impl Into<SharedString>) -> Label {
    Label::new(label).size(LabelSize::Small).color(Color::Muted)
}

fn placeholder(icon: IconName, message: impl Into<SharedString>) -> Div {
    v_flex()
        .size_full()
        .min_w_0()
        .min_h_0()
        .p_3()
        .gap_2()
        .items_center()
        .justify_center()
        .child(
            Icon::new(icon)
                .size(IconSize::Custom(rems(1.65)))
                .color(Color::Muted),
        )
        .child(muted(message).text_center().line_clamp(5))
}

fn icon_button(id: &'static str, icon: IconName, label: &'static str) -> IconButton {
    IconButton::new(id, icon)
        .icon_size(IconSize::Small)
        .tab_index(0_isize)
        .aria_label(label)
        .tooltip(Tooltip::text(label))
}

impl GradleView {
    fn header(&self, model: &Structure, cx: &Context<Self>) -> Div {
        let name = model
            .root()
            .file_name()
            .unwrap_or_default()
            .to_string_lossy();
        let summary = structure::summary(model);
        let module = self.module.and_then(|index| model.module(index));
        h_flex()
            .w_full()
            .min_w_0()
            .flex_none()
            .px_3()
            .py_2()
            .gap_2()
            .border_b_1()
            .border_color(cx.theme().colors().border)
            .child(Icon::new(IconName::ListTree).color(Color::Accent))
            .child(
                v_flex()
                    .id("gradle-project")
                    .flex_1()
                    .min_w_0()
                    .tooltip(Tooltip::text(format!(
                        "{}\n{summary}",
                        model.root().display()
                    )))
                    .child(
                        Label::new(module.map_or_else(
                            || name.to_string(),
                            |(path, _)| format!("{name}  /  {path}"),
                        ))
                        .weight(FontWeight::MEDIUM)
                        .truncate_middle(),
                    )
                    .child(muted(summary).truncate()),
            )
            .when(model.included().next().is_some(), |bar| {
                bar.child(
                    div()
                        .max_w(rems(12.))
                        .min_w_0()
                        .child(self.build_menu(model, cx)),
                )
            })
            .when(module.is_some(), |bar| {
                bar.child(
                    icon_button(
                        "gradle-all-modules",
                        IconName::ArrowLeft,
                        ui::t("Show all modules"),
                    )
                    .on_click(cx.listener(|view, _, window, cx| view.scope(None, window, cx))),
                )
            })
            .child(
                icon_button(
                    "gradle-refresh",
                    IconName::RotateCw,
                    ui::t("Refresh Gradle project"),
                )
                .on_click(cx.listener(|view, _, window, cx| view.confirm_import(window, cx))),
            )
    }

    fn sidebar(&self, cx: &Context<Self>) -> impl IntoElement {
        v_flex()
            .id("gradle-sections")
            .w(rems(13.))
            .h_full()
            .flex_none()
            .min_h_0()
            .p_1p5()
            .gap_0p5()
            .overflow_y_scroll()
            .bg(cx.theme().colors().panel_background)
            .border_r_1()
            .border_color(cx.theme().colors().border)
            .children(
                self.sections()
                    .iter()
                    .copied()
                    .enumerate()
                    .map(|(index, section)| {
                        let selected = section == self.section;
                        let color = if selected {
                            Color::Accent
                        } else {
                            Color::Muted
                        };
                        let count = self.count(section);
                        ListItem::new(("gradle-section", index))
                            .inset(true)
                            .rounded()
                            .height(rems(2.0))
                            .aria_role(gpui::Role::Button)
                            .aria_label(format!("{} · {count}", section.label()))
                            .toggle_state(selected)
                            .start_slot(
                                Icon::new(section.icon()).size(IconSize::Small).color(color),
                            )
                            .child(
                                div().flex_1().min_w_0().child(
                                    Label::new(section.label())
                                        .size(LabelSize::Small)
                                        .truncate(),
                                ),
                            )
                            .end_slot(
                                muted(count.to_string())
                                    .size(LabelSize::XSmall)
                                    .color(color),
                            )
                            .on_click(cx.listener(move |view, _, window, cx| {
                                view.choose(section, window, cx)
                            }))
                    }),
            )
    }

    fn select_build(&mut self, path: Option<String>, window: &mut Window, cx: &mut Context<Self>) {
        if self.pending.is_some()
            || self.visible(cx).is_none_or(|model| {
                path.as_deref().is_some_and(|selected| {
                    selected != ":" && !model.included().any(|(build, _)| build == selected)
                })
            })
        {
            return;
        }
        self.build = path;
        self.module = None;
        self.clear_search(window, cx);
        self.choose(self.section, window, cx);
    }

    fn build_menu(&self, model: &Structure, cx: &Context<Self>) -> PopoverMenu<ContextMenu> {
        let active = self
            .module
            .and_then(|index| model.module(index))
            .map(|(_, build)| build.to_owned())
            .or_else(|| self.build.clone());
        let label = match active.as_deref() {
            None => format!("{} ({})", ui::t("All builds"), model.included().count() + 1),
            Some(":") => ui::t("Main build").to_owned(),
            Some(path) => path.to_owned(),
        };
        let model = model.clone();
        let view = cx.weak_entity();
        PopoverMenu::new("gradle-build-menu")
            .with_handle(self.build_menu.clone())
            .trigger_with_tooltip(
                Button::new("gradle-build-picker", label.clone())
                    .start_icon(Icon::new(IconName::Folder).size(IconSize::Small))
                    .end_icon(Icon::new(IconName::ChevronDown).size(IconSize::XSmall))
                    .aria_label(format!("{} · {label}", ui::t("Select Gradle build")))
                    .label_size(LabelSize::Small)
                    .truncate(true)
                    .tab_index(0_isize),
                Tooltip::text(format!("{} · {label}", ui::t("Select Gradle build"))),
            )
            .menu(move |window, cx| {
                Some(ContextMenu::build(window, cx, |mut menu, _, _| {
                    let roots = [
                        (None, ui::t("All builds").to_owned()),
                        (
                            Some(":".to_owned()),
                            format!(
                                "{} · {}",
                                ui::t("Main build"),
                                model
                                    .root()
                                    .file_name()
                                    .unwrap_or_default()
                                    .to_string_lossy()
                            ),
                        ),
                    ];
                    let included = model.included().map(|(build, directory)| {
                        let directory = directory.file_name().unwrap_or_default().to_string_lossy();
                        (Some(build.to_owned()), format!("{build} · {directory}"))
                    });
                    for (path, title) in roots.into_iter().chain(included) {
                        let view = view.clone();
                        let model = model.clone();
                        menu = menu.toggleable_entry(
                            title,
                            active == path,
                            IconPosition::End,
                            None,
                            move |window, cx| {
                                view.update(cx, |view, cx| {
                                    if view.visible(cx).is_some_and(|current| current.same(&model))
                                    {
                                        view.select_build(path.clone(), window, cx);
                                    }
                                })
                                .log_err();
                            },
                        );
                    }
                    menu
                }))
            })
    }

    fn section_menu(&self, cx: &Context<Self>) -> PopoverMenu<ContextMenu> {
        let view = cx.weak_entity();
        let current = self.section;
        let sections = self.sections();
        let counts = sections
            .iter()
            .map(|section| self.count(*section))
            .collect::<Vec<_>>();
        PopoverMenu::new("gradle-section-menu")
            .trigger_with_tooltip(
                Button::new("gradle-section-picker", current.label())
                    .start_icon(Icon::new(current.icon()).size(IconSize::Small))
                    .end_icon(Icon::new(IconName::ChevronDown).size(IconSize::XSmall))
                    .label_size(LabelSize::Small)
                    .tab_index(0_isize)
                    .truncate(true),
                Tooltip::text(current.label()),
            )
            .menu(move |window, cx| {
                Some(ContextMenu::build(window, cx, |mut menu, _, _| {
                    for (section, count) in sections.iter().copied().zip(&counts) {
                        let view = view.clone();
                        menu = menu.toggleable_entry(
                            format!("{} · {count}", section.label()),
                            section == current,
                            IconPosition::End,
                            None,
                            move |window, cx| {
                                view.update(cx, |view, cx| view.choose(section, window, cx))
                                    .log_err();
                            },
                        );
                    }
                    menu
                }))
            })
    }

    fn controls(&self, cx: &Context<Self>) -> Div {
        let heading = h_flex()
            .min_w_0()
            .gap_2()
            .justify_between()
            .when(self.compact, |bar| {
                bar.w_full().child(self.section_menu(cx))
            })
            .when(!self.compact, |bar| {
                bar.flex_1().child(
                    Label::new(self.section.label())
                        .size(LabelSize::Small)
                        .weight(FontWeight::MEDIUM),
                )
            })
            .child(muted(format!(
                "{} / {}",
                self.matches.len(),
                self.count(self.section)
            )));
        let search = h_flex()
            .gap_1()
            .min_w_0()
            .when(self.compact, |bar| bar.w_full())
            .when(!self.compact, |bar| bar.flex_1().max_w(rems(24.)))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .capture_action(
                        cx.listener(|view, _: &editor::actions::Cancel, window, cx| {
                            view.navigate("escape", window, cx);
                        }),
                    )
                    .capture_action(cx.listener(|view, _: &menu::Cancel, window, cx| {
                        view.navigate("escape", window, cx);
                    }))
                    .capture_action(cx.listener(
                        |view, _: &editor::actions::Newline, window, cx| {
                            view.navigate("enter", window, cx);
                        },
                    ))
                    .capture_action(cx.listener(|view, _: &menu::Confirm, window, cx| {
                        view.navigate("enter", window, cx);
                    }))
                    .child(self.search.clone()),
            )
            .when(!self.search.read(cx).text(cx).is_empty(), |bar| {
                bar.child(
                    icon_button("gradle-clear", IconName::Close, ui::t("Clear search"))
                        .on_click(cx.listener(|view, _, window, cx| view.clear_search(window, cx))),
                )
            });
        if self.compact { v_flex() } else { h_flex() }
            .w_full()
            .min_w_0()
            .flex_none()
            .gap_2()
            .px_2()
            .py_1p5()
            .child(heading)
            .child(search)
    }
}

impl GradleView {
    fn row(&self, position: usize, window: &Window, cx: &Context<Self>) -> Option<ListItem> {
        let index = *self.matches.get(position)?;
        let row = self.active_rows().get(index)?;
        let selected = self.selected == Some(position);
        let color = if row.warning {
            Color::Warning
        } else if selected {
            Color::Accent
        } else {
            Color::Muted
        };
        let summary = format!("{} · {}\n{}", row.section.label(), row.title, row.subtitle);
        let (icon, color) = row
            .target
            .as_ref()
            .and_then(|target| self.test_icon(target, cx))
            .unwrap_or_else(|| {
                (
                    if row.warning {
                        IconName::Warning
                    } else {
                        row.section.icon()
                    },
                    color,
                )
            });
        let rows = self.active_rows().clone();
        Some(
            ListItem::new(("gradle-row", index))
                .height(rems(3.))
                .inset(true)
                .rounded()
                .aria_role(gpui::Role::Button)
                .aria_label(summary.clone())
                .tooltip(Tooltip::text(summary))
                .toggle_state(selected)
                .when(selected && self.focus.is_focused(window), |item| {
                    item.aria_active_descendant()
                })
                .start_slot(Icon::new(icon).size(IconSize::Small).color(color))
                .child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .overflow_hidden()
                        .child(
                            Label::new(row.title.clone())
                                .weight(FontWeight::MEDIUM)
                                .truncate_middle(),
                        )
                        .child(muted(row.subtitle.clone()).truncate_middle()),
                )
                .when_some(
                    row.target
                        .as_ref()
                        .filter(|target| !matches!(target, Target::Task(_))),
                    |item, target| {
                        item.end_slot(
                            Icon::new(target.icon())
                                .size(IconSize::Small)
                                .color(Color::Muted),
                        )
                    },
                )
                .on_click(
                    cx.listener(move |view, event: &gpui::ClickEvent, window, cx| {
                        if Arc::ptr_eq(&rows, view.active_rows())
                            && view.matches.get(position) == Some(&index)
                        {
                            view.focus.focus(window, cx);
                            view.select(position, cx);
                            if event.click_count() == 2
                                && !matches!(view.target(), Some(Target::Task(_) | Target::Test(_)))
                            {
                                view.activate(window, cx);
                            }
                        }
                    }),
                ),
        )
    }

    fn detail(&self, row: &Row, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let title = h_flex()
            .w_full()
            .min_w_0()
            .gap_2()
            .child(
                div().flex_1().min_w_0().child(
                    Label::new(row.title.clone())
                        .size(LabelSize::Small)
                        .weight(FontWeight::MEDIUM)
                        .truncate_middle(),
                ),
            )
            .when_some(row.target.as_ref(), |title, target| {
                title.child(
                    Button::new("gradle-activate", target.label())
                        .label_size(LabelSize::Small)
                        .tab_index(0_isize)
                        .start_icon(Icon::new(target.icon()).size(IconSize::Small))
                        .color(Color::Accent)
                        .on_click(cx.listener(|view, _, window, cx| view.activate(window, cx))),
                )
            });
        v_flex()
            .flex_none()
            .w_full()
            .min_w_0()
            .px_3()
            .py_2()
            .gap_1()
            .border_t_1()
            .border_color(cx.theme().colors().border)
            .child(title)
            .child(
                v_flex()
                    .id("gradle-detail")
                    .min_w_0()
                    .w_full()
                    .min_h_0()
                    .max_h(rems(7.))
                    .overflow_y_scroll()
                    .track_scroll(&self.detail_scroll)
                    .child(muted(row.detail.clone()).buffer_font(cx))
                    .vertical_scrollbar_for(&self.detail_scroll, window, cx),
            )
    }

    fn content(&self, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let pane = v_flex()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .h_full()
            .overflow_hidden()
            .child(self.controls(cx))
            .children(self.test_bar(cx));
        if self.searching.is_some() {
            return pane.child(placeholder(IconName::Clock, ui::t("Searching…")));
        }
        if self.matches.is_empty() {
            let message = if self.section == Section::Tests && self.count(self.section) == 0 {
                ui::t("No Gradle tests were found in this source set.")
            } else if self.count(self.section) == 0 {
                ui::t("No entries in this section.")
            } else {
                ui::t("No matches")
            };
            return pane.child(placeholder(IconName::MagnifyingGlass, message));
        }
        let list = uniform_list(
            "gradle-list",
            self.matches.len(),
            cx.processor(|view, range: Range<usize>, window, cx| {
                range
                    .filter_map(|position| view.row(position, window, cx))
                    .collect::<Vec<_>>()
            }),
        )
        .track_scroll(&self.list_scroll)
        .size_full();
        let selected = self
            .selected
            .and_then(|position| self.matches.get(position))
            .and_then(|index| self.active_rows().get(*index));
        pane.child(
            div()
                .flex_1()
                .min_h_0()
                .min_w_0()
                .w_full()
                .px_1()
                .py_1()
                .child(list)
                .vertical_scrollbar_for(&self.list_scroll, window, cx),
        )
        .when_some(selected, |pane, row| {
            pane.child(self.detail(row, window, cx))
        })
    }
}

impl Render for GradleView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let owner = cx.entity();
        let compact = self.compact;
        let mut root = v_flex()
            .size_full()
            .min_w_0()
            .min_h_0()
            .overflow_hidden()
            .track_focus(&self.focus)
            .tab_group()
            .key_context("GradleProjects")
            .capture_action(cx.listener(|this, _: &menu::Cancel, window, cx| {
                if this.focus.is_focused(window) && !this.build_menu.is_deployed() {
                    this.navigate("escape", window, cx);
                }
            }))
            .capture_action(cx.listener(|this, _: &menu::Confirm, window, cx| {
                if this.focus.is_focused(window) && !this.build_menu.is_deployed() {
                    this.navigate("enter", window, cx);
                }
            }))
            .capture_key_down(cx.listener(Self::key_down))
            .bg(cx.theme().colors().editor_background)
            .child(
                canvas(
                    move |bounds, window, cx| {
                        let narrow = bounds.size.width < rems(48.).to_pixels(window.rem_size());
                        if narrow != compact {
                            owner.update(cx, |view, cx| {
                                view.compact = narrow;
                                cx.notify();
                            });
                        }
                    },
                    |_, _, _, _| (),
                )
                .absolute()
                .size_full(),
            );
        if !self.allowed(cx) {
            return root.child(placeholder(
                IconName::Lock,
                ui::t("Gradle requires a trusted, local, unshared worktree."),
            ));
        }
        if let Some((operation, _)) = &self.pending {
            let label = match (operation, self.target()) {
                (Operation::Running | Operation::Cancelling, Some(Target::Task(task))) => {
                    format!("{}\n{task}", operation.label())
                }
                (
                    Operation::Running | Operation::Cancelling,
                    Some(Target::Test(_) | Target::Case(_)),
                ) => self
                    .selected_test()
                    .map(|target| {
                        format!(
                            "{}\n{} --tests {}",
                            operation.label(),
                            target.task().task,
                            target.selector()
                        )
                    })
                    .unwrap_or_else(|| operation.label().to_owned()),
                _ => operation.label().to_owned(),
            };
            return root.child(placeholder(IconName::Clock, label).when(
                operation.cancellable(),
                |pane| {
                    pane.child(
                        Button::new("gradle-cancel", ui::t("Cancel"))
                            .tab_index(0_isize)
                            .on_click(cx.listener(|view, _, _, cx| view.cancel(cx))),
                    )
                },
            ));
        }
        if !self.owners.is_empty() && self.allowed(cx) {
            return root.child(
                v_flex()
                    .id("gradle-build-owners")
                    .size_full()
                    .min_w_0()
                    .p_3()
                    .gap_1()
                    .overflow_y_scroll()
                    .child(Label::new(ui::t("Select Gradle build")).weight(FontWeight::MEDIUM))
                    .child(muted(
                        if self
                            .owners
                            .iter()
                            .all(|model| matches!(model, Structure::Saved(_)))
                        {
                            ui::t("Last sync · Read only")
                        } else {
                            ui::t("This file belongs to more than one imported build.")
                        },
                    ))
                    .children(self.owners.iter().enumerate().map(|(index, model)| {
                        let path = model.root().display().to_string();
                        let name = model
                            .root()
                            .file_name()
                            .unwrap_or_default()
                            .to_string_lossy();
                        let state = match model {
                            Structure::Live(project) => {
                                format!("Gradle {}", project.gradle_version)
                            }
                            Structure::Saved(_) => ui::t("Read only").to_owned(),
                        };
                        let label = format!("{name} · {state}  —  {path}");
                        let model = model.clone();
                        Button::new(("gradle-owner", index), label.clone())
                            .start_icon(Icon::new(IconName::FolderOpen).size(IconSize::Small))
                            .tab_index(0_isize)
                            .aria_label(label.clone())
                            .tooltip(Tooltip::text(label))
                            .truncate(true)
                            .on_click(cx.listener(move |view, _, window, cx| {
                                view.open_owner(&model, window, cx)
                            }))
                    })),
            );
        }
        let Some(model) = self.visible(cx) else {
            let Some(path) = &self.anchor else {
                return root.child(placeholder(
                    IconName::FolderOpen,
                    ui::t("Open a local project file to choose a Gradle build."),
                ));
            };
            let message = self.message.as_ref().map_or_else(
                || path.display().to_string(),
                |(message, _)| message.clone(),
            );
            return root.child(
                placeholder(IconName::ListTree, message).child(
                    Button::new("gradle-import", ui::t("Import Gradle project"))
                        .tab_index(0_isize)
                        .style(ButtonStyle::Filled)
                        .start_icon(Icon::new(IconName::Download).size(IconSize::Small))
                        .on_click(
                            cx.listener(|view, _, window, cx| view.confirm_import(window, cx)),
                        ),
                ),
            );
        };
        root = root.child(self.header(model, cx));
        if let Some((message, color)) = self.message.clone().or_else(|| {
            matches!(model, Structure::Live(project) if project.incomplete).then(|| {
                (
                    ui::t("Some Gradle data is unavailable.").to_owned(),
                    Color::Warning,
                )
            })
        }) {
            root = root.child(
                h_flex()
                    .id("gradle-notice")
                    .w_full()
                    .min_w_0()
                    .flex_none()
                    .gap_2()
                    .px_3()
                    .py_1()
                    .tooltip(Tooltip::text(message.clone()))
                    .child(
                        Icon::new(if color == Color::Success {
                            IconName::Check
                        } else {
                            IconName::Warning
                        })
                        .size(IconSize::Small)
                        .color(color),
                    )
                    .child(muted(message).color(color).truncate()),
            );
        }
        root.child(
            h_flex()
                .w_full()
                .flex_1()
                .min_h_0()
                .min_w_0()
                .when(!self.compact, |body| body.child(self.sidebar(cx)))
                .child(self.content(window, cx)),
        )
    }
}

impl Focusable for GradleView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl EventEmitter<()> for GradleView {}

impl Item for GradleView {
    type Event = ();

    fn deactivated(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        if matches!(
            self.pending,
            Some((
                Operation::Opening | Operation::Consent | Operation::Preparing,
                _
            ))
        ) {
            self.pending = None;
            cx.notify();
        }
    }

    fn tab_content_text(&self, _: usize, _: &App) -> SharedString {
        ui::t("Gradle Projects").into()
    }

    fn tab_icon(&self, _: &Window, _: &App) -> Option<Icon> {
        Some(Icon::new(IconName::ListTree))
    }

    fn show_toolbar(&self) -> bool {
        false
    }
}

#[cfg(feature = "test-support")]
pub fn ready(workspace: &Workspace, cx: &App) -> Option<Arc<GradleProject>> {
    let item = workspace.active_item_as::<GradleView>(cx)?;
    let view = item.read(cx);
    if view.pending.is_some() || view.searching.is_some() {
        return None;
    }
    view.current(cx).cloned()
}

#[cfg(feature = "test-support")]
pub fn saved_roots(workspace: &Workspace, cx: &App) -> Vec<PathBuf> {
    let Some(item) = workspace.active_item_as::<GradleView>(cx) else {
        return Vec::new();
    };
    let view = item.read(cx);
    view.owners
        .iter()
        .chain(view.model.iter())
        .filter_map(|model| match model {
            Structure::Live(_) => None,
            Structure::Saved(data) => Some(data.build.root.clone()),
        })
        .collect()
}

#[cfg(feature = "test-support")]
pub fn selection(workspace: &Workspace, cx: &App) -> Option<(bool, usize, usize)> {
    let item = workspace.active_item_as::<GradleView>(cx)?;
    let view = item.read(cx);
    if view.pending.is_some() || view.searching.is_some() {
        return None;
    }
    view.visible(cx)?;
    Some((
        view.compact,
        view.matches.len(),
        view.selected.unwrap_or_default(),
    ))
}

#[cfg(feature = "test-support")]
pub fn build_menu_focused(workspace: &Workspace, window: &Window, cx: &App) -> bool {
    workspace
        .active_item_as::<GradleView>(cx)
        .is_some_and(|view| view.read(cx).build_menu.is_focused(window, cx))
}

#[cfg(feature = "test-support")]
pub fn selected_task(workspace: &Workspace, cx: &App) -> Option<String> {
    ready(workspace, cx)?;
    let item = workspace.active_item_as::<GradleView>(cx)?;
    match item.read(cx).target()? {
        Target::Task(task) => Some(task.clone()),
        _ => None,
    }
}

#[cfg(feature = "test-support")]
pub fn status(workspace: &Workspace, cx: &App) -> Option<(bool, bool)> {
    let item = workspace.active_item_as::<GradleView>(cx)?;
    let view = item.read(cx);
    Some((
        view.pending.is_some() || view.searching.is_some(),
        matches!(view.message, Some((_, Color::Success))),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{TestAppContext, WindowHandle, size};
    use project::trusted_worktrees::{self, PathTrust};
    use serde_json::json;
    use workspace::MultiWorkspace;

    fn sample(project: &mut Project, cx: &mut Context<Project>) {
        let tree = project
            .visible_worktrees(cx)
            .next()
            .expect("test worktree")
            .read(cx)
            .id();
        let root = project
            .worktree_for_id(tree, cx)
            .expect("worktree")
            .read(cx)
            .abs_path()
            .to_path_buf();
        let tasks = (0..2000)
            .map(|index| format!(":assets:archive{index:04}"))
            .collect::<Vec<_>>();
        let report = json!({
            "schema": 1, "gradleVersion": "8.13", "jvmHome": root.join("runtime"),
            "jvmVersion": 21, "incomplete": false,
            "modules": [
                {
                    "path": ":", "name": "sample", "directory": root, "incomplete": false,
                    "buildFile": root.join("build.gradle.kts"),
                    "sourceSets": [], "catalogs": [], "dependencies": [], "tasks": [":help"]
                },
                {
                    "path": ":assets", "name": "assets", "parent": ":", "directory": root.join("assets"),
                    "buildFile": root.join("assets/build.gradle.kts"), "incomplete": false,
                    "sourceSets": [], "catalogs": [], "tasks": tasks,
                    "dependencies": [
                        {"scope":"configuration", "sourceSet":"", "configuration":"assetDependencies",
                         "from":":assets", "requested":"org.demo:file:1", "selected":"org.demo:file:2",
                         "test":false, "direct":true, "unresolved":false, "reason":"CONFLICT_RESOLUTION"}
                    ]
                },
                {
                    "path": ":app", "name": "app", "parent": ":", "directory": root.join("app"),
                    "buildFile": root.join("app/build.gradle.kts"), "incomplete": false,
                    "tasks": [":app:test"],
                    "sourceSets": [{
                        "name": "test", "test": true, "java": [root.join("app/src/test/java")],
                        "resources":[root.join("app/src/test/resources")], "classes":[root.join("app/build/classes/java/test")],
                        "compilerHome":root.join("toolchain"), "compilerVersion":17, "release":11
                    }],
                    "dependencies": [
                        {"scope":"compile", "sourceSet":"test", "configuration":"testCompileClasspath",
                         "from":":app", "requested":":assets", "selected":":assets", "project":":assets",
                         "test":true, "direct":true, "unresolved":false},
                        {"scope":"runtime", "sourceSet":"test", "configuration":"testRuntimeClasspath",
                         "from":":assets", "requested":"org.demo:missing:2", "test":true,
                         "direct":false, "unresolved":true}
                    ],
                    "catalogs": [
                        {"catalog":"libs", "kind":"library","alias":"widgets","value":"org.demo:widgets","version":"5","members":[]},
                        {"catalog":"libs", "kind":"version","alias":"widgets","version":"5","members":[]},
                        {"catalog":"libs", "kind":"plugin","alias":"widgets","value":"org.demo.widgets","version":"5","members":[]},
                        {"catalog":"libs", "kind":"bundle","alias":"ui","members":["org.demo:widgets","org.demo:fonts"]}
                    ]
                }
            ]
        });
        project
            .set_gradle_project_for_test(
                tree,
                root,
                &serde_json::to_vec(&report).expect("report"),
                cx,
            )
            .expect("install report");
    }

    async fn workspace(
        cx: &mut TestAppContext,
        cached: bool,
    ) -> (
        WindowHandle<MultiWorkspace>,
        impl AsRef<Path> + use<>,
        PathBuf,
    ) {
        crate::tests::init_test(cx);
        cx.update(|cx| trusted_worktrees::init(Default::default(), cx));
        let fs = project::FakeFs::new(cx.executor());
        // The project checks symlinks and Wrapper metadata on disk before prompting.
        // These inert files are never executed by a successful UI test.
        let fixture = project::gradle::fixture_directory().expect("temporary Gradle project");
        let canonical = fixture.path().canonicalize().expect("fixture root");
        let root = util::paths::SanitizedPath::new(&canonical)
            .as_path()
            .join("multiproject");
        for path in [
            "settings.gradle",
            "build.gradle.kts",
            "app/build.gradle.kts",
            "assets/build.gradle.kts",
            if cfg!(windows) {
                "gradlew.bat"
            } else {
                "gradlew"
            },
            "gradle/wrapper/gradle-wrapper.jar",
            "gradle/wrapper/gradle-wrapper.properties",
        ] {
            let file = root.join(path);
            std::fs::create_dir_all(file.parent().expect("parent")).expect("fixture directory");
            // Project Structure rejects empty Wrapper components and a
            // launcher without execute permission before showing consent.
            std::fs::write(&file, b"# inert fixture\n").expect("fixture file");
            #[cfg(unix)]
            if path == "gradlew" {
                use std::os::unix::fs::PermissionsExt as _;
                std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o500))
                    .expect("Wrapper permissions");
            }
        }
        fs.insert_tree(
            &root,
            json!({
                "settings.gradle": "",
                "build.gradle.kts": "",
                "app": {"build.gradle.kts": "plugins { application }"},
                "assets": {"build.gradle.kts": ""}
            }),
        )
        .await;
        let project = Project::test_with_worktree_trust(fs, [root.as_path()], cx).await;
        project.update(cx, |project, cx| {
            let tree = project
                .visible_worktrees(cx)
                .next()
                .expect("worktree")
                .read(cx)
                .id();
            let trust = TrustedWorktrees::try_get_global(cx).expect("trust store");
            trust.update(cx, |trust, cx| {
                trust.trust(
                    &project.worktree_store(),
                    [PathTrust::Worktree(tree)].into_iter().collect(),
                    cx,
                )
            });
            if cached {
                sample(project, cx);
            }
        });
        let handle = crate::tests::init_test_workspace(&project, cx).await;
        cx.dispatch_action(handle.into(), ShowGradleProjects);
        cx.run_until_parked();
        (handle, fixture, root)
    }

    fn with_view(
        handle: WindowHandle<MultiWorkspace>,
        cx: &mut TestAppContext,
        apply: impl FnOnce(&mut GradleView, &mut Window, &mut Context<GradleView>),
    ) {
        handle
            .update(cx, |multi, window, cx| {
                let workspace = multi.workspace().read(cx);
                assert_eq!(workspace.items_of_type::<GradleView>(cx).count(), 1);
                let item = workspace
                    .active_item_as::<GradleView>(cx)
                    .expect("Gradle view");
                item.update(cx, |view, cx| apply(view, window, cx));
            })
            .expect("workspace update");
    }

    #[gpui::test]
    async fn shared_gradle_participants_require_an_explicit_owner(cx: &mut TestAppContext) {
        let (handle, fixture, root) = workspace(cx, true).await;
        let lib = root.join("assets");
        let project = handle
            .read_with(cx, |multi, cx| multi.workspace().read(cx).project().clone())
            .expect("project");
        let model = |directory: &Path, path: &str, links: serde_json::Value| {
            json!({
                "schema":1,"gradleVersion":"8.14.3","jvmVersion":21,"jvmHome":root.join("jdk"),"incomplete":false,
                "buildPath":path,"includedBuilds":links,
                "modules":[{"path":path,"name":"sample","directory":directory,"incomplete":false,
                    "sourceSets":[],"catalogs":[],"dependencies":[],"tasks":[]}]
            })
        };
        let reports = fixture.as_ref().join("export");
        std::fs::create_dir(&reports).expect("private report folder");
        let key = "10557602b86b871f06774e27e6fa94f53ef2b8e12a902e6d301ae14933f78cd8";
        std::fs::write(reports.join("test-tasks.json"), "[]").expect("root tasks");
        std::fs::write(reports.join(format!("tests-{key}.json")), "[]").expect("library tasks");
        std::fs::write(
            reports.join(format!("member-{key}.json")),
            model(&lib, ":lib", json!([])).to_string(),
        )
        .expect("library report");
        for directory in [root.clone(), root.join("app")] {
            let data = model(
                &directory,
                ":",
                json!([{"path":":lib","directory":lib,"alias":"lib"}]),
            );
            std::fs::write(reports.join("report.json"), data.to_string()).expect("root report");
            project
                .update(cx, |project, cx| {
                    project.replay_gradle_composite_for_test(directory, &reports, cx)
                })
                .expect("composite");
        }
        cx.run_until_parked();
        with_view(handle, cx, |view, window, cx| {
            view.show(Some(lib.join("build.gradle.kts")), window, cx);
        });
        cx.run_until_parked();
        with_view(handle, cx, |view, window, cx| {
            assert_eq!(view.owners.len(), 2);
            assert!(view.model.is_none() && view.pending.is_none());
            let chosen = view
                .owners
                .iter()
                .find(|model| model.root() == root.join("app"))
                .cloned()
                .expect("app");
            view.open_owner(&chosen, window, cx);
        });
        cx.run_until_parked();
        assert!(!cx.has_pending_prompt());
        with_view(handle, cx, |view, _, cx| {
            assert_eq!(view.current(cx).expect("selection").root, root.join("app"));
            assert_eq!(view.anchor.as_ref(), Some(&root.join("app")));
            assert!(view.owners.is_empty() && view.pending.is_none());
        });
    }

    #[gpui::test]
    async fn gradle_test_filter_needs_explicit_method_selection_and_consent(
        cx: &mut TestAppContext,
    ) {
        let (handle, _fixture, root) = workspace(cx, true).await;
        let project = handle
            .read_with(cx, |multi, cx| multi.workspace().read(cx).project().clone())
            .expect("project");
        let fs = project.read_with(cx, |project, _| project.fs().as_fake());
        fs.insert_tree(root.join("app/src"),json!({"test":{"java":{"sample":{"app":{
            "WelcomeTest.java": include_str!("../../project/src/gradle/fixtures/multiproject/app/src/test/java/sample/app/WelcomeTest.java")
        }}}}})).await;
        cx.run_until_parked();
        with_view(handle, cx, |view, window, cx| {
            let tree = view.current(cx).expect("model").tree;
            let report = json!({
                "schema":1,"gradleVersion":"8.5","jvmVersion":17,"jvmHome":root.join("jdk"),"incomplete":false,
                "testTasks":[{"task":":app:test","sourceSet":"test"}],
                "modules":[{"path":":","name":"sample","directory":root,"incomplete":false,"sourceSets":[],"catalogs":[],"dependencies":[],"tasks":[]},
                    {"path":":app","parent":":","name":"app","directory":root.join("app"),"incomplete":false,
                    "sourceSets":[{"name":"test","test":true,"java":[root.join("app/src/test/java")],"classes":[root.join("app/build/classes/java/test")],"resources":[]}],
                    "catalogs":[],"dependencies":[],"tasks":[":app:test"]}]
            });
            project
                .update(cx, |project, cx| {
                    project.set_gradle_project_for_test(
                        tree,
                        root.clone(),
                        &serde_json::to_vec(&report).expect("model"),
                        cx,
                    )
                })
                .expect("test model");
            view.show(Some(root.clone()), window, cx);
        });
        cx.simulate_window_resize(handle.into(), size(px(360.), px(580.)));
        cx.run_until_parked();
        cx.simulate_keystrokes(handle.into(), "right right right right right right right");
        cx.run_until_parked();
        cx.simulate_keystrokes(handle.into(), "down enter");
        cx.run_until_parked();
        with_view(handle, cx, |view, window, cx| {
            assert!(view.section == Section::Tests && view.selected.is_none() && view.compact);
            assert_eq!(view.matches.len(), 3);
            view.search
                .read(cx)
                .editor()
                .clone()
                .set_text("usesFallbackRecipient", window, cx);
        });
        cx.run_until_parked();
        cx.simulate_keystrokes(handle.into(), "enter");
        assert!(!cx.has_pending_prompt());
        cx.simulate_keystrokes(handle.into(), "down enter");
        let (_, detail) = cx.pending_prompt().expect("test consent");
        assert!(detail.contains(":app:test --tests sample.app.WelcomeTest.usesFallbackRecipient"));
        assert!(detail.contains("--offline") && detail.contains("--rerun-tasks"));
        cx.simulate_prompt_answer(ui::t("Cancel"));
        cx.run_until_parked();
        let mut selected_page = None;
        with_view(handle, cx, |view, window, cx| {
            assert!(view.pending.is_none() && view.message.is_none());
            selected_page = Some(view.active_rows().clone());
            assert!(view.tests.is_some() && view.selected == Some(0));
            view.show(Some(root.join("app/build.gradle.kts")), window, cx);
        });
        cx.run_until_parked();
        with_view(handle, cx, |view, _, cx| {
            assert!(
                view.tests.is_some() && view.section == Section::Tests,
                "Returning from an editor in the same build lost the test page"
            );
            assert!(Arc::ptr_eq(
                view.active_rows(),
                selected_page.as_ref().expect("Test page")
            ));
            assert_eq!(view.search.read(cx).text(cx), "usesFallbackRecipient");
            assert_eq!(view.selected, Some(0));
            assert_eq!(view.matches.len(), 1);
        });
        assert!(!cx.has_pending_prompt());
    }

    #[gpui::test]
    async fn import_needs_consent_and_revocation_invalidates_the_prompt(cx: &mut TestAppContext) {
        let (handle, _fixture, root) = workspace(cx, false).await;
        let (_, detail) = cx.pending_prompt().expect("import confirmation");
        for term in ["Wrapper", "--offline", "gradlew", "multiproject"] {
            assert!(detail.contains(term));
        }
        assert!(detail.contains(root.to_str().expect("root path")));
        cx.simulate_prompt_answer(ui::t("Cancel"));
        cx.run_until_parked();
        cx.dispatch_action(handle.into(), ShowGradleProjects);
        assert!(!cx.has_pending_prompt());
        with_view(handle, cx, |view, window, cx| {
            assert!(view.pending.is_none() && view.model.is_none() && view.message.is_none());
            view.confirm_import(window, cx);
        });
        cx.run_until_parked();
        assert!(cx.has_pending_prompt());
        with_view(handle, cx, |view, _, cx| {
            let project = view.project.read(cx);
            let store = project.worktree_store().downgrade();
            let tree = project
                .visible_worktrees(cx)
                .next()
                .expect("tree")
                .read(cx)
                .id();
            let trust = TrustedWorktrees::try_get_global(cx).expect("trust");
            trust.update(cx, |trust, cx| {
                trust.restrict(store, [PathTrust::Worktree(tree)].into_iter().collect(), cx)
            });
        });
        cx.simulate_prompt_answer(ui::t("Allow once"));
        cx.run_until_parked();
        with_view(handle, cx, |view, _, cx| {
            assert!(!view.allowed(cx));
            assert!(view.anchor.is_none() && view.model.is_none() && view.pending.is_none());
        });
    }

    #[gpui::test]
    async fn compact_conflict_title_keeps_both_full_coordinates_searchable(
        cx: &mut TestAppContext,
    ) {
        let (handle, _fixture, _) = workspace(cx, true).await;
        with_view(handle, cx, |view, _, _| {
            let row = view
                .rows
                .iter()
                .find(|row| row.detail.contains("CONFLICT_RESOLUTION"))
                .expect("dependency conflict");
            assert_eq!(row.title, "org.demo:file:1 → 2");
            assert!(row.matches("org.demo:file:1") && row.matches("org.demo:file:2"));
            assert!(row.detail.contains("org.demo:file:1 → org.demo:file:2"));
        });
    }

    #[gpui::test(iterations = 3)]
    async fn search_never_selects_a_task_and_approval_is_bound_to_the_snapshot(
        cx: &mut TestAppContext,
    ) {
        let (handle, _fixture, _) = workspace(cx, true).await;
        assert!(!cx.has_pending_prompt());
        with_view(handle, cx, |view, window, cx| {
            assert_eq!(view.count(Section::Tasks), 2002);
            assert_eq!(view.count(Section::Modules), 3);
            assert_eq!(view.count(Section::Catalogs), 4);
            let aliases = view
                .rows
                .iter()
                .filter(|row| row.section == Section::Catalogs)
                .map(|row| row.title.as_str())
                .collect::<Vec<_>>();
            assert_eq!(
                aliases,
                [
                    "libs.widgets",
                    "libs.versions.widgets",
                    "libs.plugins.widgets",
                    "libs.bundles.ui"
                ]
            );
            assert_eq!(view.count(Section::Sources), 1);
            assert!(
                view.rows
                    .iter()
                    .any(|row| row.detail.contains("--release 11") && row.detail.contains("17"))
            );
            assert!(
                view.rows
                    .iter()
                    .any(|row| row.detail.contains("org.demo:fonts"))
            );
            assert!(
                view.rows
                    .iter()
                    .any(|row| row.detail.contains("assetDependencies")
                        && row.detail.contains("CONFLICT_RESOLUTION")
                        && row.detail.contains("org.demo:file:1 → org.demo:file:2"))
            );
            assert!(
                view.rows
                    .iter()
                    .any(|row| row.warning && row.title.contains("missing"))
            );
            view.choose(Section::Tasks, window, cx);
            let search = view.search.read(cx).editor().clone();
            search.set_text("stale", window, cx);
            search.set_text("ARCHIVE199", window, cx);
        });
        cx.simulate_window_resize(handle.into(), size(px(360.), px(580.)));
        cx.run_until_parked();
        with_view(handle, cx, |view, window, cx| {
            assert!(view.compact);
            assert_eq!(view.matches.len(), 10);
            assert!(view.selected.is_none());
            view.activate(window, cx);
            view.focus.focus(window, cx);
        });
        assert!(!cx.has_pending_prompt());
        cx.simulate_keystrokes(handle.into(), "down down enter");
        let (_, detail) = cx.pending_prompt().expect("task confirmation");
        assert!(detail.contains(":assets:archive1991") && detail.contains("--offline"));
        cx.simulate_prompt_answer(ui::t("Cancel"));
        cx.run_until_parked();
        with_view(handle, cx, |view, window, cx| {
            assert!(view.pending.is_none() && view.message.is_none());
            view.activate(window, cx);
            view.project.update(cx, sample);
        });
        cx.simulate_prompt_answer(ui::t("Allow once"));
        cx.run_until_parked();
        with_view(handle, cx, |view, _, _| {
            assert!(view.model.is_none() && view.pending.is_none() && view.matches.is_empty());
            assert!(view.message.is_some());
        });
    }

    #[gpui::test]
    async fn follows_a_project_dependency_and_navigates_its_build_script(cx: &mut TestAppContext) {
        let (handle, _fixture, root) = workspace(cx, true).await;
        with_view(handle, cx, |view, window, cx| {
            view.choose(Section::Dependencies, window, cx);
            view.search
                .read(cx)
                .editor()
                .clone()
                .set_text("testCompileClasspath", window, cx);
        });
        cx.run_until_parked();
        with_view(handle, cx, |view, window, cx| {
            assert_eq!(view.matches.len(), 1);
            assert!(matches!(view.target(), Some(Target::Module(_))));
            view.activate(window, cx);
        });
        cx.run_until_parked();
        with_view(handle, cx, |view, window, cx| {
            assert_eq!(view.count(Section::Tasks), 2000);
            assert_eq!(view.count(Section::Sources), 0);
            view.choose(Section::Build, window, cx);
        });
        cx.run_until_parked();
        with_view(handle, cx, |view, window, cx| {
            assert!(
                matches!(view.target(), Some(Target::File(path)) if path.ends_with("assets/build.gradle.kts"))
            );
            view.activate(window, cx);
        });
        cx.run_until_parked();
        handle
            .read_with(cx, |multi, cx| {
                let workspace = multi.workspace().read(cx);
                assert!(workspace.active_item_as::<editor::Editor>(cx).is_some());
                assert_eq!(
                    active_anchor(workspace, cx),
                    Some(root.join("assets/build.gradle.kts"))
                );
            })
            .expect("editor");
        cx.dispatch_action(handle.into(), ShowGradleProjects);
        cx.run_until_parked();
        assert!(!cx.has_pending_prompt());
        with_view(handle, cx, |view, window, cx| {
            view.scope(None, window, cx);
            view.confirm_import(window, cx);
        });
        cx.run_until_parked();
        assert!(cx.has_pending_prompt());
        cx.simulate_prompt_answer(ui::t("Cancel"));
        cx.run_until_parked();
        with_view(handle, cx, |view, _, cx| {
            assert!(view.current(cx).is_some());
            assert_eq!(view.count(Section::Modules), 3);
        });
    }

    #[gpui::test]
    async fn keyboard_selects_a_task_explicitly_and_escape_cancels_discovery(
        cx: &mut TestAppContext,
    ) {
        let (handle, _fixture, _) = workspace(cx, true).await;
        cx.simulate_keystrokes(handle.into(), "right right right right right right /");
        cx.run_until_parked();
        with_view(handle, cx, |view, window, cx| {
            assert!(view.section == Section::Tasks);
            assert!(view.search.focus_handle(cx).contains_focused(window, cx));
            view.search
                .read(cx)
                .editor()
                .clone()
                .set_text(":app:test", window, cx);
        });
        cx.run_until_parked();
        cx.simulate_keystrokes(handle.into(), "enter");
        assert!(!cx.has_pending_prompt());
        cx.simulate_keystrokes(handle.into(), "down");
        with_view(handle, cx, |view, window, cx| {
            assert!(matches!(view.target(), Some(Target::Task(name)) if name == ":app:test"));
            view.focus.focus(window, cx);
            view.start(Operation::Preparing, futures::future::pending(), window, cx);
        });
        cx.simulate_keystrokes(handle.into(), "escape");
        cx.run_until_parked();
        with_view(handle, cx, |view, _, cx| {
            assert!(view.pending.is_none() && view.current(cx).is_some());
        });
    }

    #[gpui::test]
    async fn multiple_roots_require_an_active_file(cx: &mut TestAppContext) {
        crate::tests::init_test(cx);
        let fs = project::FakeFs::new(cx.executor());
        let roots = [
            Path::new(util::path!("/first")),
            Path::new(util::path!("/second")),
        ];
        for root in roots {
            fs.insert_tree(root, json!({"settings.gradle": ""})).await;
        }
        let project = Project::test(fs, roots, cx).await;
        let handle = crate::tests::init_test_workspace(&project, cx).await;
        cx.dispatch_action(handle.into(), ShowGradleProjects);
        cx.run_until_parked();
        assert!(!cx.has_pending_prompt());
        with_view(handle, cx, |view, _, _| {
            assert!(view.anchor.is_none() && view.pending.is_none());
        });
    }
}
