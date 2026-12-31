use super::{JavaWorkspace, Source, parameters, toolbar};
use anyhow::{Context as _, Result, ensure};
use gpui::{
    DismissEvent, Entity, EventEmitter, FocusHandle, Focusable, ScrollHandle, Task, WeakEntity,
};
use project::{
    Project, WorktreeId,
    debugger::java::{
        ApplicationFile, JavaCatalog, application_jdk, run_jdk_selection, scenario,
        validate_scenario,
    },
    java_project::JavaProjectSnapshot,
    java_runtime::{self, JdkInstallation, JdkInventory},
    spring::dashboard::{BootConfig, BootOptionOrder},
    trusted_worktrees::{TrustedWorktrees, TrustedWorktreesEvent},
};
use serde_json::json;
use std::{
    cell::Cell,
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    rc::Rc,
    sync::Arc,
    time::Duration,
};
use task::DebugScenario;
use ui::{
    ContextMenu, DropdownMenu, DropdownStyle, Switch, SwitchLabelPosition, TintColor, ToggleState,
    Tooltip, WithScrollbar, prelude::*,
};
use ui_input::InputField;
use util::ResultExt as _;
use workspace::{DismissDecision, ModalView, Toast, Workspace, notifications::NotificationId};

pub(crate) enum Initial {
    Saved(DebugScenario),
    Main(DebugScenario),
}

pub(crate) fn open(
    workspace: &mut Workspace,
    seed: Option<(WorktreeId, Initial)>,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let project = workspace.project().clone();
    let selected = seed.or_else(|| {
        let (tree, scenario) = toolbar(workspace)?.read(cx).selected_application()?;
        Some((tree, Initial::Saved(scenario)))
    });
    let source = Source::active(workspace, cx);
    let tree = selected
        .as_ref()
        .map(|(tree, _)| *tree)
        .or_else(|| workspace.active_item_as::<JavaWorkspace>(cx)?.read(cx).tree)
        .or_else(|| source.as_ref().map(|file| file.tree))
        .or_else(|| {
            workspace
                .active_project_path(cx)
                .map(|path| path.worktree_id)
        })
        .or_else(|| {
            let mut roots = project
                .read(cx)
                .visible_worktrees(cx)
                .filter(|tree| !tree.read(cx).is_single_file());
            let only = roots.next()?.read(cx).id();
            roots.next().is_none().then_some(only)
        });
    let Some(tree) = tree else {
        workspace.show_toast(
            Toast::new(
                NotificationId::unique::<ApplicationEditor>(),
                ui::t("Choose a Java project file first."),
            ),
            cx,
        );
        return;
    };
    let owner = cx.weak_entity();
    workspace.toggle_modal::<ApplicationEditor, _>(window, cx, |window, cx| {
        let mut editor = ApplicationEditor {
            owner,
            project,
            tree,
            focus: cx.focus_handle(),
            seed: selected.map(|(_, scenario)| scenario),
            source: source
                .filter(|file| file.tree == tree)
                .map(|file| file.path),
            state: None,
            loading: None,
            saving: false,
            error: None,
            scroll: ScrollHandle::new(),
            active_row: Rc::default(),
            confirming: false,
            closing: false,
        };
        if let Some(trust) = TrustedWorktrees::try_get_global(cx) {
            let store = editor.project.read(cx).worktree_store().downgrade();
            cx.subscribe(&trust, move |editor, _, event, cx| {
                if let TrustedWorktreesEvent::Restricted(owner, _) = event
                    && *owner == store
                    && !editor.trusted(cx)
                {
                    editor.loading = None;
                    editor.state = None;
                    editor.seed = None;
                    editor.error =
                        Some(ui::t("Open a trusted, unshared local worktree").to_owned());
                    cx.notify();
                }
            })
            .detach();
        }
        cx.subscribe(&editor.project, |editor, _, event, cx| {
            if matches!(
                event,
                project::Event::RemoteIdChanged(_) | project::Event::Closed
            ) || matches!(event, project::Event::WorktreeRemoved(id) if *id == editor.tree)
            {
                editor.state = None;
                editor.seed = None;
                editor.loading = None;
                editor.closing = true;
                cx.emit(DismissEvent);
            }
        })
        .detach();
        editor.load(window, cx);
        editor
    });
}

struct ApplicationEditor {
    owner: WeakEntity<Workspace>,
    project: Entity<Project>,
    tree: WorktreeId,
    focus: FocusHandle,
    seed: Option<Initial>,
    source: Option<PathBuf>,
    state: Option<Loaded>,
    loading: Option<Task<()>>,
    saving: bool,
    error: Option<String>,
    scroll: ScrollHandle,
    active_row: Rc<Cell<Option<gpui::Bounds<Pixels>>>>,
    confirming: bool,
    closing: bool,
}

struct Loaded {
    file: ApplicationFile,
    catalog: JavaCatalog,
    model: Arc<JavaProjectSnapshot>,
    jdks: JdkInventory,
    targets: Vec<DebugScenario>,
    spring: BTreeSet<usize>,
    original: Option<DebugScenario>,
    form: Form,
}

#[derive(Clone, Default, PartialEq, Eq)]
struct Draft {
    name: String,
    module: Option<String>,
    main: Option<usize>,
    jdk: Option<u32>,
    vm: String,
    args: String,
    order: BootOptionOrder,
    profiles: String,
    port: String,
    cwd: String,
    env: Vec<(String, String)>,
    stop: bool,
}

fn string(scenario: &DebugScenario, key: &str) -> Option<String> {
    scenario.config[key].as_str().map(str::to_owned)
}

fn target_index(targets: &[DebugScenario], config: &DebugScenario) -> Option<usize> {
    let mut indices = targets.iter().enumerate().filter(|(_, target)| {
        target.config["mainClass"] == config.config["mainClass"]
            && config.config["projectName"]
                .as_str()
                .is_none_or(|name| target.config["projectName"] == name)
            && config.config["moduleDirectory"]
                .as_str()
                .is_none_or(|directory| {
                    target.config["moduleDirectory"]
                        .as_str()
                        .is_some_and(|relative| Path::new(directory) == Path::new(relative))
                })
    });
    let (index, _) = indices.next()?;
    indices.next().is_none().then_some(index)
}

impl Draft {
    fn from_scenario(targets: &[DebugScenario], config: &DebugScenario) -> Self {
        let main = target_index(targets, config);
        let display = |key: &str| {
            let values = config.config[key]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|value| value.as_str().map(str::to_owned))
                .collect::<Vec<_>>();
            parameters::display(&values)
        };
        Self {
            name: config.label.to_string(),
            module: main
                .and_then(|index| targets.get(index))
                .and_then(|target| string(target, "moduleDirectory"))
                .or_else(|| string(config, "moduleDirectory")),
            main,
            jdk: config.config["jdkVersion"]
                .as_u64()
                .and_then(|version| version.try_into().ok()),
            vm: display("vmArgs"),
            args: display("args"),
            order: BootOptionOrder::default(),
            profiles: String::new(),
            port: String::new(),
            cwd: string(config, "cwd").unwrap_or_default(),
            env: config.config["env"]
                .as_object()
                .into_iter()
                .flatten()
                .filter_map(|(key, value)| Some((key.clone(), value.as_str()?.to_owned())))
                .collect(),
            stop: config.config["stopOnEntry"] == true,
        }
    }

    fn use_spring_fields(&mut self, original: &DebugScenario) {
        if let Some(boot) = BootConfig::application_fields(original) {
            self.order = boot.order;
            self.profiles = boot.profiles.join(", ");
            self.port = boot.port.map(|port| port.to_string()).unwrap_or_default();
            self.args = parameters::display(&boot.args);
            self.vm = parameters::display(&boot.vm_args);
        }
    }

    fn build(&self, targets: &[DebugScenario]) -> Result<DebugScenario> {
        let name = self.name.trim();
        ensure!(
            !name.is_empty() && !name.chars().any(char::is_control),
            "{}",
            ui::t("Enter a configuration name.")
        );
        let target = self
            .main
            .and_then(|index| targets.get(index))
            .filter(|target| target.config["moduleDirectory"].as_str() == self.module.as_deref())
            .context(ui::t("Select a main class in this module."))?;
        let mut config = target.config.clone();
        if let Some(jdk) = self.jdk {
            config["jdkVersion"] = json!(jdk);
        }
        for (key, value, label) in [
            ("vmArgs", &self.vm, ui::t("VM options")),
            ("args", &self.args, ui::t("Program arguments")),
        ] {
            let values =
                parameters::parse(value).map_err(|error| anyhow::anyhow!("{label} · {error}"))?;
            if !values.is_empty() {
                config[key] = json!(values);
            }
        }
        if !self.cwd.is_empty() {
            ensure!(
                !self.cwd.contains(['\0', '\n', '\r'])
                    && !Path::new(&self.cwd)
                        .components()
                        .any(|component| component == std::path::Component::ParentDir),
                "{}",
                ui::t("Choose a working directory inside the selected Java project.")
            );
            config["cwd"] = json!(self.cwd);
        }
        if !self.env.is_empty() {
            let mut env = BTreeMap::new();
            for (key, value) in &self.env {
                ensure!(
                    !key.is_empty() && !key.contains(['=', '\0', '\r', '\n']) && key.trim() == key,
                    "{}",
                    ui::t("Enter a valid environment variable name.")
                );
                ensure!(
                    env.insert(key, value).is_none(),
                    "{}",
                    ui::t("Environment variable names must be unique.")
                );
            }
            config["env"] = json!(env);
        }
        if self.stop {
            config["stopOnEntry"] = json!(true);
        }
        let mut application = scenario(name.to_owned(), config);
        if !self.profiles.trim().is_empty() || !self.port.trim().is_empty() {
            let profiles = self
                .profiles
                .split(',')
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .map(str::to_owned)
                .collect();
            let port = crate::spring_dashboard::port(&self.port, false)?;
            BootConfig::set_application_options(&mut application, profiles, port, self.order)?;
        }
        validate_scenario(&application)?;
        Ok(application)
    }
}

struct EnvironmentRow {
    name: Entity<InputField>,
    value: Entity<InputField>,
}

struct Form {
    initial: Draft,
    name: Entity<InputField>,
    module: Option<String>,
    main: Option<usize>,
    jdk: Option<u32>,
    vm: Entity<InputField>,
    args: Entity<InputField>,
    profiles: Entity<InputField>,
    port: Entity<InputField>,
    cwd: Entity<InputField>,
    env: Vec<EnvironmentRow>,
    stop: bool,
}

fn input(
    placeholder: &str,
    value: &str,
    masked: bool,
    window: &mut Window,
    cx: &mut Context<ApplicationEditor>,
) -> Entity<InputField> {
    let field = cx.new(|cx| {
        let field = InputField::new(window, cx, placeholder).tab_index(0);
        let field = if masked { field.masked(true) } else { field };
        field.set_text(value, window, cx);
        field
    });
    let owner = cx.weak_entity();
    field
        .read(cx)
        .editor()
        .clone()
        .subscribe(
            Box::new(move |event, _, cx| {
                if let ui_input::ErasedEditorEvent::BufferEdited = event {
                    owner
                        .update(cx, |editor, cx| {
                            editor.error = None;
                            editor.confirming = false;
                            cx.notify();
                        })
                        .log_err();
                }
            }),
            window,
            cx,
        )
        .detach();
    field
}

impl EnvironmentRow {
    fn new(
        name: &str,
        value: &str,
        window: &mut Window,
        cx: &mut Context<ApplicationEditor>,
    ) -> Self {
        Self {
            name: input(ui::t("Variable name"), name, false, window, cx),
            value: input(ui::t("Value"), value, true, window, cx),
        }
    }
}

impl Form {
    fn new(draft: Draft, window: &mut Window, cx: &mut Context<ApplicationEditor>) -> Self {
        let form = Self {
            name: input(ui::t("Configuration name"), &draft.name, false, window, cx),
            module: draft.module.clone(),
            main: draft.main,
            jdk: draft.jdk,
            vm: input("-Xmx1g -ea", &draft.vm, false, window, cx),
            args: input(ui::t("Program arguments"), &draft.args, false, window, cx),
            profiles: input("local, dev", &draft.profiles, false, window, cx),
            port: input(
                ui::t("Default or 0 for a random port"),
                &draft.port,
                false,
                window,
                cx,
            ),
            cwd: input(ui::t("Module directory"), &draft.cwd, false, window, cx),
            env: draft
                .env
                .iter()
                .map(|(name, value)| EnvironmentRow::new(name, value, window, cx))
                .collect(),
            stop: draft.stop,
            initial: draft,
        };
        form.name.read(cx).editor().clone().select_all(window, cx);
        form.name.focus_handle(cx).focus(window, cx);
        form
    }

    fn values(&self, cx: &App) -> Draft {
        Draft {
            name: self.name.read(cx).text(cx),
            module: self.module.clone(),
            main: self.main,
            jdk: self.jdk,
            vm: self.vm.read(cx).text(cx),
            args: self.args.read(cx).text(cx),
            order: self.initial.order,
            profiles: self.profiles.read(cx).text(cx),
            port: self.port.read(cx).text(cx),
            cwd: self.cwd.read(cx).text(cx),
            env: self
                .env
                .iter()
                .map(|row| (row.name.read(cx).text(cx), row.value.read(cx).text(cx)))
                .collect(),
            stop: self.stop,
        }
    }

    fn select_main(
        &mut self,
        index: usize,
        targets: &[DebugScenario],
        window: &mut Window,
        cx: &mut App,
    ) {
        let Some(next) = targets.get(index) else {
            return;
        };
        let name = self.name.read(cx).text(cx);
        if name.is_empty()
            || self
                .main
                .and_then(|index| targets.get(index))
                .is_some_and(|old| old.label.as_ref() == name)
        {
            self.name
                .read(cx)
                .editor()
                .clone()
                .set_text(&next.label, window, cx);
        }
        self.module = string(next, "moduleDirectory");
        self.main = Some(index);
    }

    fn select_module(
        &mut self,
        module: String,
        targets: &[DebugScenario],
        window: &mut Window,
        cx: &mut App,
    ) {
        let current = self.main.and_then(|index| targets.get(index));
        let mut choices = targets
            .iter()
            .enumerate()
            .filter(|(_, target)| target.config["moduleDirectory"] == module);
        let matching = choices.clone().find(|(_, next)| {
            current.is_some_and(|previous| previous.config["mainClass"] == next.config["mainClass"])
        });
        let index = matching.or_else(|| {
            let one = choices.next()?;
            choices.next().is_none().then_some(one)
        });
        if let Some((index, _)) = index {
            self.select_main(index, targets, window, cx);
        } else {
            if let Some(previous) = current
                && previous.label.as_ref() == self.name.read(cx).text(cx)
            {
                self.name.read(cx).editor().clone().clear(window, cx);
            }
            self.module = Some(module);
            self.main = None;
        }
    }

    fn editing_text(&self, window: &Window, cx: &App) -> bool {
        self.fields()
            .any(|field| field.focus_handle(cx).contains_focused(window, cx))
    }

    fn fields(&self) -> impl Iterator<Item = &Entity<InputField>> {
        [
            &self.name,
            &self.vm,
            &self.args,
            &self.cwd,
            &self.profiles,
            &self.port,
        ]
        .into_iter()
        .chain(self.env.iter().flat_map(|row| [&row.name, &row.value]))
    }

    fn read_only(&self, read_only: bool, cx: &mut App) {
        for field in self.fields() {
            field.read(cx).editor().clone().set_read_only(read_only, cx);
        }
    }
}

fn initial_draft(
    applications: &[DebugScenario],
    targets: &[DebugScenario],
    seed: Option<&DebugScenario>,
    preferred: Option<&DebugScenario>,
) -> Result<(Option<DebugScenario>, Draft)> {
    if let Some(saved) = seed {
        // A pinned definition can be older than the file watcher. It must
        // never become the template for a new row after deletion or rename.
        let current = applications
            .iter()
            .find(|row| *row == saved)
            .context(ui::t(
                "The project or debug configuration changed. Reload the configurations.",
            ))?;
        return Ok((
            Some(current.clone()),
            Draft::from_scenario(targets, current),
        ));
    }
    let original = if let Some(target) = preferred {
        let index = target_index(targets, target)
            .context(ui::t("Main class not found in the selected module."))?;
        let mut matches = applications
            .iter()
            .filter(|row| target_index(targets, row) == Some(index));
        let first = matches.next();
        if matches.next().is_some() {
            None
        } else {
            first
        }
    } else {
        applications.first()
    }
    .cloned();
    let draft = original
        .as_ref()
        .or(preferred)
        .or_else(|| targets.first().filter(|_| targets.len() == 1))
        .map(|app| Draft::from_scenario(targets, app))
        .unwrap_or_default();
    Ok((original, draft))
}

impl Loaded {
    fn jdk(&self, cx: &App) -> Result<&JdkInstallation> {
        let relative = self
            .form
            .module
            .as_deref()
            .context(ui::t("Choose a module."))?;
        let module = self
            .model
            .module(&self.model.root.join(relative))
            .context(ui::t("Choose a module."))?;
        let selection = run_jdk_selection(
            &self.model,
            module,
            &java_runtime::jdk_settings(cx),
            self.form.name.read(cx).text(cx).trim(),
        );
        application_jdk(&self.jdks, &selection, self.form.jdk)
    }

    fn scenario(&self, cx: &App) -> Result<DebugScenario> {
        let draft = self.form.values(cx);
        let application = draft.build(&self.targets)?;
        ensure!(
            draft.main.is_some_and(|index| self.spring.contains(&index))
                || (draft.profiles.is_empty() && draft.port.is_empty()),
            "{}",
            ui::t("Choose a Spring Boot main class or clear the profiles and server port.")
        );
        ensure!(
            self.model
                .root
                .join(&draft.cwd)
                .starts_with(&self.model.root),
            "{}",
            ui::t("Choose a working directory inside the selected Java project.")
        );
        ensure!(
            !self
                .file
                .applications()
                .iter()
                .any(|row| row.label == application.label && Some(row) != self.original.as_ref()),
            "{}",
            ui::t("A configuration already uses this name.")
        );
        self.jdk(cx)?;
        Ok(application)
    }

    fn from_data(
        file: ApplicationFile,
        catalog: JavaCatalog,
        jdks: JdkInventory,
        model: Arc<JavaProjectSnapshot>,
        spring: BTreeSet<usize>,
        seed: Option<&Initial>,
        source: Option<&Path>,
        window: &mut Window,
        cx: &mut Context<ApplicationEditor>,
    ) -> Result<Self> {
        let targets = catalog
            .applications
            .iter()
            .map(|entry| entry.application(&model))
            .collect::<Result<Vec<_>>>()?;
        let mut targets = targets;
        let mut names = BTreeMap::new();
        for target in &targets {
            if let Some(class) = target.config["mainClass"]
                .as_str()
                .and_then(|main| main.rsplit('.').next())
            {
                *names.entry(class.to_owned()).or_insert(0usize) += 1;
            }
        }
        for target in &mut targets {
            let Some(class) = target.config["mainClass"]
                .as_str()
                .and_then(|main| main.rsplit('.').next())
            else {
                continue;
            };
            let folder = target.config["moduleDirectory"]
                .as_str()
                .filter(|dir| *dir != ".")
                .or_else(|| target.config["projectName"].as_str());
            target.label = match folder {
                Some(module) if names.get(class).is_some_and(|count| *count > 1) => {
                    format!("{class} · {module}").into()
                }
                _ => class.to_owned().into(),
            };
        }
        let preferred = source.and_then(|path| {
            let mut matches = catalog
                .applications
                .iter()
                .enumerate()
                .filter(|(_, entry)| entry.path == path);
            let (index, _) = matches.next()?;
            matches
                .next()
                .is_none()
                .then(|| targets.get(index))
                .flatten()
        });
        let (saved, preferred) = match seed {
            Some(Initial::Saved(row)) => (Some(row), None),
            Some(Initial::Main(target)) => (None, Some(target)),
            None => (None, preferred),
        };
        let preferred = preferred
            .and_then(|entry| target_index(&targets, entry))
            .and_then(|index| targets.get(index));
        let (original, mut draft) = initial_draft(file.applications(), &targets, saved, preferred)?;
        if let Some(application) = &original
            && draft.main.is_some_and(|index| spring.contains(&index))
        {
            draft.use_spring_fields(application);
        }
        let form = Form::new(draft, window, cx);
        Ok(Self {
            file,
            catalog,
            jdks,
            model,
            targets,
            spring,
            original,
            form,
        })
    }
}

impl ApplicationEditor {
    fn trusted(&self, cx: &App) -> bool {
        let project = self.project.read(cx);
        project.is_local()
            && !project.is_read_only(cx)
            && !project.is_shared()
            && TrustedWorktrees::try_get_global(cx).is_some_and(|trust| {
                trust
                    .read(cx)
                    .worktree_trust_version(&project.worktree_store(), self.tree, cx)
                    .is_some()
            })
    }

    fn load(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.loading.is_some() || self.saving {
            return;
        }
        self.state = None;
        self.error = None;
        if !self.trusted(cx) {
            self.error = Some(ui::t("Open a trusted, unshared local worktree").to_owned());
            cx.notify();
            return;
        }
        let tree = self.tree;
        let (file, catalog) = self.project.update(cx, |project, cx| {
            (
                project.load_java_applications(tree, cx),
                project.java_application_catalog(tree, cx),
            )
        });
        self.loading = Some(cx.spawn_in(window, async move |editor, cx| {
            let data = futures::try_join!(file, catalog);
            editor
                .update_in(cx, |editor, window, cx| {
                    editor.loading = None;
                    let loaded = data.and_then(|(file, (catalog, jdks))| {
                        ensure!(
                            catalog.tree == tree && catalog.is_current(cx),
                            "{}",
                            ui::t("Java project changed. Refresh to continue.")
                        );
                        let model = editor
                            .project
                            .read(cx)
                            .java_project(tree)
                            .and_then(|state| state.snapshot().cloned())
                            .context(ui::t("Java project changed. Refresh to continue."))?;
                        let spring = editor
                            .project
                            .read(cx)
                            .spring_project(tree)
                            .map(|project| {
                                let mains = project
                                    .main_classes
                                    .iter()
                                    .map(|entry| (&entry.module, &entry.ty, &entry.location.path))
                                    .collect::<BTreeSet<_>>();
                                catalog
                                    .applications
                                    .iter()
                                    .enumerate()
                                    .filter_map(|(index, entry)| {
                                        mains
                                            .contains(&(
                                                &entry.module,
                                                &entry.main_class,
                                                &entry.path,
                                            ))
                                            .then_some(index)
                                    })
                                    .collect()
                            })
                            .unwrap_or_default();
                        Loaded::from_data(
                            file,
                            catalog,
                            jdks,
                            model,
                            spring,
                            editor.seed.as_ref(),
                            editor.source.as_deref(),
                            window,
                            cx,
                        )
                    });
                    match loaded {
                        Ok(state) => {
                            editor.state = Some(state);
                            editor.seed = None;
                        }
                        Err(error) => {
                            editor.seed = None;
                            editor.error = Some(ui::t(&error.to_string()).to_owned());
                        }
                    }
                    cx.notify();
                })
                .log_err();
        }));
        cx.notify();
    }
}

#[derive(Clone)]
enum Change {
    Configuration(Option<usize>),
    Duplicate,
    Module(String),
    Main(usize),
    Jdk(Option<u32>),
    Reset,
}

impl Change {
    fn replaces_form(&self) -> bool {
        matches!(self, Self::Configuration(_) | Self::Duplicate)
    }
}

impl ApplicationEditor {
    fn dirty(&self, cx: &App) -> bool {
        self.state
            .as_ref()
            .is_some_and(|state| state.form.initial != state.form.values(cx))
    }

    fn change(&mut self, change: Change, window: &mut Window, cx: &mut Context<Self>) {
        if self.saving {
            return;
        }
        if change.replaces_form() && self.dirty(cx) {
            self.error = Some(
                ui::t("Save or reset your changes before switching configurations.").to_owned(),
            );
            cx.notify();
            return;
        }
        let Some(state) = self.state.as_mut() else {
            return;
        };
        match change {
            Change::Module(module) => state.form.select_module(module, &state.targets, window, cx),
            Change::Main(index) => state.form.select_main(index, &state.targets, window, cx),
            Change::Jdk(version) => state.form.jdk = version,
            Change::Configuration(index) => {
                let original = index
                    .and_then(|index| state.file.applications().get(index))
                    .cloned();
                let target = original.as_ref().or_else(|| {
                    state
                        .form
                        .main
                        .and_then(|index| state.targets.get(index))
                        .or_else(|| state.targets.first().filter(|_| state.targets.len() == 1))
                });
                let mut draft = target
                    .map(|target| Draft::from_scenario(&state.targets, target))
                    .unwrap_or_default();
                if index.is_none() {
                    draft.name.clear();
                } else if let Some(config) = &original
                    && draft
                        .main
                        .is_some_and(|index| state.spring.contains(&index))
                {
                    draft.use_spring_fields(config);
                }
                state.original = original;
                state.form = Form::new(draft, window, cx);
                self.scroll.set_offset(gpui::point(px(0.), px(0.)));
            }
            Change::Duplicate => {
                let mut draft = state.form.values(cx);
                draft.name = ui::t("Copy of {}").replace("{}", &draft.name);
                state.original = None;
                state.form = Form::new(draft, window, cx);
            }
            Change::Reset => {
                state.form = Form::new(state.form.initial.clone(), window, cx);
            }
        }
        self.confirming = false;
        self.error = None;
        cx.notify();
    }

    fn save(&mut self, cx: &mut Context<Self>) {
        if self.saving || self.confirming {
            return;
        }
        let Some(state) = &self.state else { return };
        let scenario = state.scenario(cx).and_then(|application| {
            ensure!(
                state.catalog.is_current(cx)
                    && self.trusted(cx)
                    && self.owner.upgrade().is_some_and(|workspace| {
                        let workspace = workspace.read(cx);
                        crate::run_toolbar::current_workspace(workspace, &self.owner, cx)
                            && !workspace.persistence_suspended()
                    }),
                "{}",
                ui::t("Java project changed. Refresh to continue.")
            );
            Ok(application)
        });
        let scenario = match scenario {
            Ok(scenario) => scenario,
            Err(error) => {
                self.error = Some(ui::t(&error.to_string()).to_owned());
                cx.notify();
                return;
            }
        };
        self.error = None;
        self.saving = true;
        state.form.read_only(true, cx);
        let save = state
            .file
            .save(state.original.as_ref(), scenario.clone(), cx);
        let tree = self.tree;
        let owner = self.owner.clone();
        cx.spawn(async move |editor, cx| {
            let result = save.await;
            if result.is_ok() {
                // Commit the selection only once the worktree has observed the
                // exact saved definition. Never synthesize an inventory entry.
                for attempt in 0..40 {
                    let current = editor.update(cx, |editor, cx| {
                        editor.state.as_ref().is_some_and(|state| state.catalog.is_current(cx))
                    });
                    if !current.unwrap_or(false) {
                        break;
                    }
                    let selected = owner.update(cx, |workspace, cx| {
                        toolbar(workspace).is_some_and(|bar| bar.update(cx, |bar, cx|
                            bar.select_application(workspace, tree, &scenario, cx)))
                    });
                    if selected.unwrap_or(false) {
                        break;
                    }
                    if attempt == 39 {
                        owner.update(cx, |workspace, cx| {
                            workspace.show_toast(Toast::new(NotificationId::unique::<ApplicationEditor>(),
                                ui::t("Configuration saved. Select it after the project refreshes.")), cx);
                        }).log_err();
                        break;
                    }
                    cx.background_executor().timer(Duration::from_millis(50)).await;
                }
            }
            editor.update(cx, |editor, cx| {
                editor.saving = false;
                if let Err(error) = result {
                    if let Some(state) = &editor.state {
                        state.form.read_only(false, cx);
                    }
                    editor.error = Some(ui::t(&error.to_string()).to_owned());
                    cx.notify();
                } else {
                    editor.closing = true;
                    cx.emit(DismissEvent);
                }
            }).log_err();
        }).detach();
        cx.notify();
    }

    fn close(&mut self, cx: &mut Context<Self>) {
        if !self.saving {
            self.closing = true;
            cx.emit(DismissEvent);
        }
    }

    fn picker(
        &self,
        id: &'static str,
        label: &'static str,
        display: String,
        choices: Vec<(String, bool, Change)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> DropdownMenu {
        let disabled = self.saving || choices.is_empty();
        let owner = cx.weak_entity();
        let menu = ContextMenu::build(window, cx, move |mut menu, _, _| {
            for (text, selected, change) in choices {
                let owner = owner.clone();
                menu = menu.toggleable_entry(
                    text,
                    selected,
                    IconPosition::End,
                    None,
                    move |window, cx| {
                        owner
                            .update(cx, |editor, cx| editor.change(change.clone(), window, cx))
                            .log_err();
                    },
                );
            }
            menu
        });
        DropdownMenu::new_with_element(
            id,
            h_flex()
                .min_w_0()
                .flex_1()
                .child(Label::new(display.clone()).truncate_middle())
                .into_any_element(),
            menu,
        )
        .style(DropdownStyle::Outlined)
        .full_width(true)
        .aria_label(label)
        .aria_value(display.clone())
        .trigger_tooltip(Tooltip::text(display))
        .disabled(disabled)
        .tab_index(0)
    }
}

impl EventEmitter<DismissEvent> for ApplicationEditor {}
impl Focusable for ApplicationEditor {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl ModalView for ApplicationEditor {
    fn fade_out_background(&self) -> bool {
        true
    }

    fn on_before_dismiss(&mut self, _: &mut Window, cx: &mut Context<Self>) -> DismissDecision {
        if self.saving {
            return DismissDecision::Dismiss(false);
        }
        if !self.closing && self.dirty(cx) {
            self.confirming = true;
            cx.notify();
            return DismissDecision::Dismiss(false);
        }
        DismissDecision::Dismiss(true)
    }
}

struct FieldFocus {
    handle: FocusHandle,
    viewport: Cell<Option<gpui::Bounds<Pixels>>>,
}

pub(crate) fn visible_field(
    label: &'static str,
    element: impl IntoElement,
    scroll: &ScrollHandle,
    active: Option<Rc<Cell<Option<gpui::Bounds<Pixels>>>>>,
    window: &mut Window,
    cx: &mut App,
) -> Div {
    let state = window.use_keyed_state(label, cx, |_, cx| FieldFocus {
        handle: cx.focus_handle(),
        viewport: Cell::new(None),
    });
    let scroll = scroll.clone();
    div()
        .w_full()
        .flex_none()
        .track_focus(&state.read(cx).handle)
        .on_children_prepainted(move |bounds, window, cx| {
            let state = state.read(cx);
            if !state.handle.contains_focused(window, cx) {
                state.viewport.set(None);
                return;
            }
            let Some(bounds) = bounds.first().copied() else {
                return;
            };
            if let Some(active) = &active {
                active.set(Some(bounds));
            }
            let viewport = scroll.bounds();
            // A validation message can shrink the viewport without a focus
            // change. Leave manual scrolling alone until either changes.
            if state.viewport.replace(Some(viewport)) == Some(viewport) {
                return;
            }
            let inset = px(4.);
            let delta = if bounds.top() < viewport.top() + inset
                || bounds.size.height > viewport.size.height
            {
                viewport.top() + inset - bounds.top()
            } else if bounds.bottom() > viewport.bottom() - inset {
                viewport.bottom() - inset - bounds.bottom()
            } else {
                return;
            };
            let mut offset = scroll.offset();
            offset.y += delta;
            scroll.set_offset(offset);
            window.defer(cx, |window, _| window.refresh());
        })
        .child(element)
}

fn row(label: &'static str, control: impl IntoElement, narrow: bool) -> Div {
    let layout = if narrow { v_flex() } else { h_flex() };
    layout
        .w_full()
        .min_w_0()
        .flex_none()
        .gap_1()
        .child(
            div()
                .when(!narrow, |view| view.w(rems(9.5)).flex_none())
                .child(Label::new(label)),
        )
        .child(
            div()
                .min_w_0()
                .when(!narrow, |view| view.flex_1())
                .child(control),
        )
}

fn runtime_name(installation: &JdkInstallation) -> String {
    format!("JDK {} · {}", installation.version, installation.vendor)
}

impl ApplicationEditor {
    fn chooser(
        &self,
        state: &Loaded,
        narrow: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let new = ui::t("New Configuration");
        let selected = state.original.as_ref();
        let add = IconButton::toolbar("java-create", IconName::Plus, new)
            .tooltip(Tooltip::text(new))
            .tab_index(0_isize)
            .disabled(self.saving)
            .on_click(cx.listener(|editor, _, window, cx| {
                editor.change(Change::Configuration(None), window, cx)
            }));
        let duplicate = IconButton::toolbar(
            "java-copy",
            IconName::Copy,
            ui::t("Duplicate Configuration"),
        )
        .tooltip(Tooltip::text(ui::t("Duplicate Configuration")))
        .tab_index(0_isize)
        .disabled(
            self.saving || self.dirty(cx) || state.original.is_none() || state.form.main.is_none(),
        )
        .on_click(
            cx.listener(|editor, _, window, cx| editor.change(Change::Duplicate, window, cx)),
        );
        let border = cx.theme().colors().border;
        if narrow {
            let choices = state
                .file
                .applications()
                .iter()
                .enumerate()
                .map(|(index, entry)| {
                    (
                        entry.label.to_string(),
                        selected == Some(entry),
                        Change::Configuration(Some(index)),
                    )
                })
                .collect();
            let picker = self.picker(
                "java-configurations",
                ui::t("Java Application"),
                selected.map_or_else(|| new.to_owned(), |entry| entry.label.to_string()),
                choices,
                window,
                cx,
            );
            return h_flex()
                .w_full()
                .flex_none()
                .border_b_1()
                .border_color(border)
                .p_1p5()
                .gap_1()
                .child(div().flex_1().min_w_0().child(picker))
                .child(add)
                .child(duplicate)
                .into_any_element();
        }
        let entries = state
            .file
            .applications()
            .iter()
            .enumerate()
            .map(|(index, entry)| {
                let module = entry.config["projectName"].as_str().unwrap_or_default();
                let text = format!("{} · {module}", entry.label);
                Button::new(("java-config", index), entry.label.clone())
                    .full_width()
                    .truncate(true)
                    .tab_index(0_isize)
                    .start_icon(
                        Icon::new(IconName::PlayOutlined)
                            .size(IconSize::Small)
                            .color(Color::Success),
                    )
                    .toggle_state(selected == Some(entry))
                    .selected_style(ButtonStyle::Tinted(TintColor::Accent))
                    .tooltip(Tooltip::text(text))
                    .disabled(self.saving)
                    .on_click(cx.listener(move |editor, _, window, cx| {
                        editor.change(Change::Configuration(Some(index)), window, cx)
                    }))
            });
        v_flex()
            .w(rems(14.))
            .bg(cx.theme().colors().panel_background)
            .h_full()
            .flex_none()
            .border_r_1()
            .border_color(border)
            .child(
                h_flex()
                    .w_full()
                    .border_b_1()
                    .border_color(border)
                    .p_1p5()
                    .gap_0p5()
                    .child(
                        div().flex_1().min_w_0().child(
                            Label::new(ui::t("Java Application"))
                                .size(LabelSize::Small)
                                .truncate(),
                        ),
                    )
                    .child(add)
                    .child(duplicate),
            )
            .child(
                v_flex()
                    .id("java-configuration-list")
                    .flex_1()
                    .min_h_0()
                    .py_1()
                    .px_1()
                    .gap_0p5()
                    .overflow_y_scroll()
                    .children(entries)
                    .when(selected.is_none(), |column| {
                        column.child(
                            Button::new("java-unsaved", {
                                let name = state.form.name.read(cx).text(cx);
                                if name.is_empty() {
                                    new.to_owned()
                                } else {
                                    name
                                }
                            })
                            .toggle_state(true)
                            .selected_style(ButtonStyle::Tinted(TintColor::Accent))
                            .full_width()
                            .truncate(true)
                            .start_icon(
                                Icon::new(IconName::PlayOutlined)
                                    .size(IconSize::Small)
                                    .color(Color::Success),
                            ),
                        )
                    }),
            )
            .into_any_element()
    }

    fn form(
        &self,
        state: &Loaded,
        narrow: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let form = &state.form;
        let mut modules = BTreeMap::new();
        let mut classes = Vec::new();
        for (index, target) in state.targets.iter().enumerate() {
            let (Some(module), Some(name), Some(main)) = (
                string(target, "moduleDirectory"),
                string(target, "projectName"),
                string(target, "mainClass"),
            ) else {
                continue;
            };
            if Some(&module) == form.module.as_ref() {
                classes.push((main, form.main == Some(index), Change::Main(index)));
            }
            let display = if name == module || module == "." {
                name
            } else {
                format!("{name} · {module}")
            };
            modules.insert(module, display);
        }
        let current_module = form
            .module
            .as_ref()
            .and_then(|directory| modules.get(directory))
            .cloned()
            .unwrap_or_else(|| ui::t("Choose a module.").to_owned());
        let choices = modules
            .into_iter()
            .map(|(directory, name)| {
                (
                    name,
                    Some(&directory) == form.module.as_ref(),
                    Change::Module(directory),
                )
            })
            .collect();
        let module = self.picker(
            "java-app-module",
            ui::t("Module"),
            current_module,
            choices,
            window,
            cx,
        );
        let main = form
            .main
            .and_then(|index| state.targets.get(index))
            .and_then(|target| string(target, "mainClass"))
            .unwrap_or_else(|| ui::t("Select a main class in this module.").to_owned());
        let main = self.picker(
            "java-app-class",
            ui::t("Main class"),
            main,
            classes,
            window,
            cx,
        );
        let inherited = ui::t("Use project settings");
        let jdks = state
            .jdks
            .installations
            .iter()
            .map(|jdk| jdk.major)
            .collect::<BTreeSet<_>>();
        let mut choices = vec![(inherited.to_owned(), form.jdk.is_none(), Change::Jdk(None))];
        choices.extend(jdks.into_iter().rev().map(|major| {
            (
                format!("JDK {major}"),
                form.jdk == Some(major),
                Change::Jdk(Some(major)),
            )
        }));
        let runtime = state.jdk(cx).map(|jdk| runtime_name(jdk));
        let display = match (form.jdk, &runtime) {
            (None, Ok(version)) => format!("{inherited} · {version}"),
            (None, Err(_)) => inherited.to_owned(),
            (Some(_), Ok(version)) => version.clone(),
            (Some(major), Err(_)) => format!("JDK {major}"),
        };
        let runtime_picker = self.picker(
            "java-app-jdk",
            ui::t("Run JDK"),
            display,
            choices,
            window,
            cx,
        );
        let stop = Switch::new(
            "java-app-stop",
            if form.stop {
                ToggleState::Selected
            } else {
                ToggleState::Unselected
            },
        )
        .label(ui::t("Stop on entry when debugging"))
        .label_position(SwitchLabelPosition::End)
        .tab_index(0_isize)
        .disabled(self.saving)
        .on_click(cx.listener(|editor, value: &ToggleState, _, cx| {
            if let Some(state) = editor.state.as_mut() {
                state.form.stop = value.selected();
                cx.notify();
            }
        }));
        let add_environment = Button::new("java-add-environment", ui::t("Add variable"))
            .start_icon(Icon::new(IconName::Plus).size(IconSize::Small))
            .label_size(LabelSize::Small)
            .tab_index(0_isize)
            .disabled(self.saving)
            .on_click(cx.listener(|editor, _, window, cx| {
                if let Some(state) = &mut editor.state {
                    let row = EnvironmentRow::new("", "", window, cx);
                    row.name.focus_handle(cx).focus(window, cx);
                    state.form.env.push(row);
                    cx.notify();
                }
            }));
        let env = v_flex()
            .min_w_0()
            .gap_1()
            .children(form.env.iter().enumerate().map(|(index, variable)| {
                let remove = ui::t("Remove variable");
                h_flex()
                    .min_w_0()
                    .w_full()
                    .gap_1()
                    .child(div().flex_1().min_w_0().child(variable.name.clone()))
                    .child(div().flex_1().min_w_0().child(variable.value.clone()))
                    .child(
                        IconButton::toolbar(
                            ("remove-java-variable", index),
                            IconName::Trash,
                            remove,
                        )
                        .tooltip(Tooltip::text(remove))
                        .tab_index(0_isize)
                        .disabled(self.saving)
                        .on_click(cx.listener(move |editor, _, _, cx| {
                            if let Some(state) = &mut editor.state
                                && index < state.form.env.len()
                            {
                                state.form.env.remove(index);
                                cx.notify();
                            }
                        })),
                    )
            }))
            .child(h_flex().child(add_environment));
        let show_spring = form.main.is_some_and(|index| state.spring.contains(&index))
            || !form.profiles.read(cx).is_empty(cx)
            || !form.port.read(cx).is_empty(cx);
        let stripe = cx.theme().colors().border;
        let mut field = |label: &'static str, control: AnyElement| {
            visible_field(
                label,
                row(label, control, narrow),
                &self.scroll,
                Some(self.active_row.clone()),
                window,
                cx,
            )
        };
        v_flex()
            .id("java-app-properties")
            .flex_1()
            .min_h_0()
            .min_w_0()
            .h_full()
            .overflow_y_scroll()
            .track_scroll(&self.scroll)
            .p_3()
            .gap_2()
            .child(field(ui::t("Name"), form.name.clone().into_any_element()))
            .child(
                h_flex()
                    .gap_2()
                    .flex_none()
                    .mt_1()
                    .child(
                        Label::new(ui::t("Build and run"))
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                    )
                    .child(div().flex_1().h_px().bg(stripe)),
            )
            .child(field(ui::t("Module"), module.into_any_element()))
            .child(field(ui::t("Run JDK"), runtime_picker.into_any_element()))
            .when_some(
                runtime.err().filter(|_| form.module.is_some()),
                |column, error| {
                    column.child(
                        Label::new(ui::t(&error.to_string()).to_owned())
                            .color(Color::Warning)
                            .size(LabelSize::Small),
                    )
                },
            )
            .child(field(ui::t("Main class"), main.into_any_element()))
            .when(show_spring, |column| {
                column
                    .child(field(
                        ui::t("Active profiles"),
                        form.profiles.clone().into_any_element(),
                    ))
                    .child(field(
                        ui::t("Server port"),
                        form.port.clone().into_any_element(),
                    ))
            })
            .child(field(
                ui::t("VM options"),
                form.vm.clone().into_any_element(),
            ))
            .child(field(
                ui::t("Program arguments"),
                form.args.clone().into_any_element(),
            ))
            .child(field(
                ui::t("Working directory"),
                form.cwd.clone().into_any_element(),
            ))
            .child(field(
                ui::t("Environment variables"),
                env.into_any_element(),
            ))
            .child(field(ui::t("Debugger"), stop.into_any_element()))
            .child(
                h_flex()
                    .gap_1p5()
                    .flex_none()
                    .mt_1()
                    .child(
                        Icon::new(IconName::Check)
                            .color(Color::Muted)
                            .size(IconSize::Small),
                    )
                    .child(
                        Label::new(ui::t("Build module before launch"))
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                    ),
            )
            .vertical_scrollbar_for(&self.scroll, window, cx)
    }
}

impl Render for ApplicationEditor {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let viewport = window.viewport_size();
        let width =
            (viewport.width - px(24.)).clamp(px(1.), rems(57.).to_pixels(window.rem_size()));
        let max_height = if self
            .state
            .as_ref()
            .is_some_and(|state| !state.form.env.is_empty())
        {
            39.
        } else {
            34.
        };
        let height =
            (viewport.height * 0.77).clamp(px(1.), rems(max_height).to_pixels(window.rem_size()));
        let stacked = width < rems(42.).to_pixels(window.rem_size());
        let narrow = width < rems(31.).to_pixels(window.rem_size());
        let title = ui::t("Run/Debug Configurations");
        let border = cx.theme().colors().border;
        let dirty = self.dirty(cx);
        let warning = self
            .state
            .as_ref()
            .and_then(|state| state.catalog.warnings.first())
            .cloned();
        let status = if self.confirming {
            Some((
                ui::t("Discard changes to this configuration?").to_owned(),
                Color::Warning,
            ))
        } else if let Some(error) = &self.error {
            Some((error.clone(), Color::Error))
        } else {
            warning.map(|warning| (warning, Color::Warning))
        };
        let body = if stacked { v_flex() } else { h_flex() };
        let titlebar = h_flex()
            .flex_none()
            .h_10()
            .bg(cx.theme().colors().title_bar_background)
            .px_3()
            .gap_2()
            .border_b_1()
            .border_color(border)
            .child(
                Icon::new(IconName::PlayFilled)
                    .size(IconSize::Small)
                    .color(Color::Success),
            )
            .child(Label::new(title))
            .child(div().flex_1().min_w_0().overflow_hidden().when_some(
                self.project.read(cx).worktree_for_id(self.tree, cx),
                |view, tree| {
                    view.child(
                        Label::new(tree.read(cx).root_name().to_string())
                            .size(LabelSize::Small)
                            .color(Color::Muted)
                            .truncate(),
                    )
                },
            ))
            .child(
                IconButton::toolbar("java-app-reload", IconName::RotateCw, ui::t("Refresh"))
                    .tooltip(Tooltip::text(ui::t("Refresh")))
                    .tab_index(0_isize)
                    .disabled(self.loading.is_some() || self.saving || dirty)
                    .on_click(cx.listener(|editor, _, window, cx| editor.load(window, cx))),
            );
        v_flex()
            .id("java-application-editor")
            .debug_selector(|| "java-application-editor".into())
            .w(width)
            .h(height)
            .min_w_0()
            .min_h_0()
            .elevation_3(cx)
            .overflow_hidden()
            .track_focus(&self.focus)
            .role(gpui::Role::Dialog)
            .aria_label(title)
            .key_context("JavaApplication")
            .tab_group()
            .capture_key_down(
                cx.listener(|editor, event: &gpui::KeyDownEvent, window, cx| {
                    let key = &event.keystroke;
                    if key.key == "tab"
                        && !key.modifiers.control
                        && !key.modifiers.alt
                        && !key.modifiers.platform
                    {
                        if key.modifiers.shift {
                            window.focus_prev(cx)
                        } else {
                            window.focus_next(cx)
                        }
                    } else if key.key == "enter"
                        && !key.modifiers.modified()
                        && editor
                            .state
                            .as_ref()
                            .is_some_and(|state| state.form.editing_text(window, cx))
                    {
                        editor.save(cx);
                    } else {
                        return;
                    }
                    window.prevent_default();
                    cx.stop_propagation();
                }),
            )
            .on_action(cx.listener(|editor, _: &menu::Cancel, _, cx| {
                if editor.confirming {
                    editor.confirming = false;
                    cx.notify();
                } else {
                    cx.emit(DismissEvent);
                }
            }))
            .on_action(cx.listener(|editor, _: &menu::Confirm, _, cx| editor.save(cx)))
            .child(titlebar)
            .child(
                body.w_full()
                    .min_h_0()
                    .min_w_0()
                    .flex_1()
                    .overflow_hidden()
                    .map(|body| {
                        if let Some(state) = &self.state {
                            body.child(self.chooser(state, stacked, window, cx))
                                .child(self.form(state, narrow, window, cx))
                        } else {
                            let label = if self.loading.is_some() {
                                ui::t("Loading run configurations")
                            } else {
                                ui::t("Java Application")
                            };
                            body.child(
                                v_flex()
                                    .size_full()
                                    .items_center()
                                    .justify_center()
                                    .gap_2()
                                    .child(Label::new(label).color(Color::Muted))
                                    .when(self.loading.is_none(), |column| {
                                        column.child(
                                            Button::new("java-config-retry", ui::t("Retry"))
                                                .style(ButtonStyle::Filled)
                                                .tab_index(0_isize)
                                                .on_click(cx.listener(|editor, _, window, cx| {
                                                    editor.load(window, cx)
                                                })),
                                        )
                                    }),
                            )
                        }
                    }),
            )
            .when_some(status, |view, (message, color)| {
                view.child(
                    h_flex()
                        .flex_none()
                        .px_3()
                        .py_1()
                        .w_full()
                        .gap_1p5()
                        .border_t_1()
                        .border_color(border)
                        .child(Label::new(message).size(LabelSize::Small).color(color)),
                )
            })
            .child(
                h_flex()
                    .w_full()
                    .flex_none()
                    .gap_2()
                    .px_3()
                    .py_2()
                    .border_t_1()
                    .border_color(border)
                    .map(|bar| {
                        if self.confirming {
                            bar.child(div().flex_1())
                                .child(
                                    Button::new("java-keep-editing", ui::t("Continue Editing"))
                                        .tab_index(0_isize)
                                        .on_click(cx.listener(|editor, _, _, cx| {
                                            editor.confirming = false;
                                            cx.notify();
                                        })),
                                )
                                .child(
                                    Button::new("java-discard", ui::t("Discard Changes"))
                                        .tab_index(0_isize)
                                        .color(Color::Error)
                                        .on_click(cx.listener(|editor, _, _, cx| editor.close(cx))),
                                )
                        } else {
                            bar.when(dirty, |bar| {
                                bar.child(
                                    Button::new("java-app-reset", ui::t("Reset"))
                                        .tab_index(0_isize)
                                        .disabled(self.saving)
                                        .on_click(cx.listener(|editor, _, window, cx| {
                                            editor.change(Change::Reset, window, cx)
                                        })),
                                )
                            })
                            .child(div().flex_1())
                            .child(
                                Button::new("java-app-cancel", ui::t("Cancel"))
                                    .tab_index(0_isize)
                                    .disabled(self.saving)
                                    .on_click(cx.listener(|editor, _, _, cx| editor.close(cx))),
                            )
                            .child(
                                Button::new(
                                    "java-app-save",
                                    if self.saving {
                                        ui::t("Saving…")
                                    } else {
                                        ui::t("Save")
                                    },
                                )
                                .tab_index(0_isize)
                                .style(ButtonStyle::Tinted(TintColor::Accent))
                                .width(rems(5.))
                                .disabled(self.state.is_none() || self.saving)
                                .on_click(cx.listener(|editor, _, _, cx| editor.save(cx))),
                            )
                        }
                    }),
            )
    }
}

#[cfg(feature = "test-support")]
pub struct ApplicationPreview {
    pub ready: bool,
    pub invalid: bool,
    pub name_focused: bool,
    pub arguments_focused: bool,
    pub field_visible: bool,
    pub vm_focused: bool,
    pub profiles_focused: bool,
    pub port_focused: bool,
    pub spring: bool,
    pub confirmed: bool,
    pub count: usize,
    pub jdk: Option<u32>,
}

#[cfg(feature = "test-support")]
impl ApplicationPreview {
    pub fn read(workspace: &Workspace, window: &Window, cx: &App) -> Option<Self> {
        let editor = workspace.active_modal::<ApplicationEditor>(cx)?;
        let editor = editor.read(cx);
        let state = editor.state.as_ref();
        Some(Self {
            ready: state.is_some() && !editor.saving,
            invalid: editor.error.is_some(),
            name_focused: state.is_some_and(|state| {
                state
                    .form
                    .name
                    .focus_handle(cx)
                    .contains_focused(window, cx)
            }),
            field_visible: editor.active_row.get().is_some_and(|bounds| {
                let viewport = editor.scroll.bounds();
                bounds.top() >= viewport.top() && bounds.bottom() <= viewport.bottom()
            }),
            arguments_focused: state.is_some_and(|state| {
                state
                    .form
                    .args
                    .focus_handle(cx)
                    .contains_focused(window, cx)
            }),
            spring: state.is_some_and(|state| {
                state
                    .form
                    .main
                    .is_some_and(|index| state.spring.contains(&index))
            }),
            profiles_focused: state.is_some_and(|state| {
                state
                    .form
                    .profiles
                    .focus_handle(cx)
                    .contains_focused(window, cx)
            }),
            port_focused: state.is_some_and(|state| {
                state
                    .form
                    .port
                    .focus_handle(cx)
                    .contains_focused(window, cx)
            }),
            vm_focused: state
                .is_some_and(|state| state.form.vm.focus_handle(cx).contains_focused(window, cx)),
            confirmed: editor.confirming,
            count: state.map_or(0, |state| state.targets.len()),
            jdk: state
                .and_then(|state| state.jdk(cx).ok())
                .map(|jdk| jdk.major),
        })
    }

    pub fn is_selected(workspace: &Workspace, tree: WorktreeId, label: &str, cx: &App) -> bool {
        toolbar(workspace)
            .and_then(|toolbar| toolbar.read(cx).selected_application())
            .is_some_and(|(id, scenario)| id == tree && scenario.label.as_ref() == label)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{TestAppContext, VisualTestContext};

    fn targets() -> [DebugScenario; 3] {
        [("app", "p.Main"), ("lib","p.Main"), ("lib","p.Smoke")].map(|(module,main)| {
            scenario(format!("{module} · {main}"), json!({
                "request":"launch","moduleDirectory":module,"projectName":module,"mainClass":main,
            }))
        })
    }

    #[test]
    fn java_application_deleted_or_replaced_saved_entry_cannot_seed_a_new_configuration() {
        let targets = targets();
        let mut original = targets.first().expect("main").clone();
        original.config["args"] = json!(["old"]);
        let mut replaced = original.clone();
        replaced.config["args"] = json!(["new"]);
        let (stored, draft) = initial_draft(
            std::slice::from_ref(&original),
            &targets,
            Some(&original),
            None,
        )
        .expect("current configuration");
        assert_eq!(stored.as_ref(), Some(&original));
        assert_eq!(draft.args, "old");
        let (stored, draft) =
            initial_draft(&[], &targets, None, targets.first()).expect("new from discovered main");
        assert!(stored.is_none());
        assert!(draft.args.is_empty());
        assert!(initial_draft(&[], &targets, Some(&original), None).is_err());
        assert!(initial_draft(&[replaced], &targets, Some(&original), None).is_err());
    }

    #[test]
    fn java_application_duplication_respects_the_unsaved_changes_guard() {
        assert!(Change::Duplicate.replaces_form());
        assert!(Change::Configuration(None).replaces_form());
        assert!(!Change::Module("app".into()).replaces_form());
        assert!(!Change::Jdk(Some(21)).replaces_form());
    }

    #[test]
    fn java_application_reopens_only_the_matching_module_and_class() -> Result<()> {
        let targets = targets();
        let legacy = scenario(
            "Old".into(),
            json!({"request":"launch","mainClass":"p.Main"}),
        );
        let mut draft = Draft::from_scenario(&targets, &legacy);
        assert!(draft.main.is_none());
        assert!(draft.build(&targets).is_err());
        let mut custom = targets.get(1).context("library")?.clone();
        custom.label = "Library release".into();
        custom.config["jdkVersion"] = json!(21);
        custom.config["vmArgs"] = json!(["-Dname=one two", "-Xmx1g"]);
        custom.config["args"] = json!([
            "--target",
            "世界",
            "",
            "a b",
            "C:\\Work Files\\",
            "x;y",
            "*"
        ]);
        custom.config["cwd"] = json!("lib");
        custom.config["stopOnEntry"] = json!(true);
        custom.config["env"] = json!({"REGION":"a=b ","PROFILE":"local"});
        draft = Draft::from_scenario(&targets, &custom);
        assert_eq!(draft.main, Some(1));
        assert_eq!(draft.build(&targets)?, custom);
        draft.module = Some("app".into());
        assert!(draft.build(&targets).is_err());
        Ok(())
    }

    #[test]
    fn spring_boundary_unrepresentable_switches_survive_editor_and_service_round_trips()
    -> Result<()> {
        let targets = targets();
        let mut app = targets.first().context("target")?.clone();
        for profiles in ["", "qa,,blue", "dev, qa", "qa,"] {
            app.config["vmArgs"] = json!([format!("-Dspring.profiles.active={profiles}"), "-ea"]);
            app.config["args"] = json!(["--server.port=0001", "--debug"]);
            let mut fields = Draft::from_scenario(&targets, &app);
            fields.use_spring_fields(&app);
            assert_eq!(fields.build(&targets)?.config, app.config);
        }
        Ok(())
    }

    #[test]
    fn spring_boundary_editor_reads_profiles_with_custom_fields_and_keeps_option_order()
    -> Result<()> {
        let targets = targets();
        let mut app = targets.first().context("target")?.clone();
        app.config["args"] = json!(["--server.port=8082", "--debug"]);
        app.config["vmArgs"] = json!(["-Dspring.profiles.active=blue", "-Xmx256m"]);
        for custom in [true, false] {
            if custom {
                app.config["env"] = json!({"REGION":"east"});
            } else {
                app.config.as_object_mut().context("config")?.remove("env");
            }
            let mut fields = Draft::from_scenario(&targets, &app);
            fields.use_spring_fields(&app);
            assert_eq!(fields.profiles, "blue");
            assert_eq!(fields.port, "8082");
            assert_eq!(fields.build(&targets)?, app);
        }
        Ok(())
    }

    #[test]
    fn spring_boundary_preserves_argument_order_when_saved() -> Result<()> {
        let targets = targets();
        let mut app = targets.first().context("target")?.clone();
        app.config["args"] = json!(["--server.port=8082", "--debug"]);
        let mut fields = Draft::from_scenario(&targets, &app);
        fields.use_spring_fields(&app);
        assert_eq!(fields.build(&targets)?.config["args"], app.config["args"]);
        Ok(())
    }

    #[test]
    fn spring_application_options_round_trip_across_both_editors() -> Result<()> {
        let targets = targets();
        let mut draft = Draft::from_scenario(&targets, targets.first().context("app")?);
        draft.vm = "-Xmx256m".into();
        draft.profiles = "local, qa".into();
        draft.args = "--debug".into();
        draft.port = "0".into();
        draft.stop = true;
        let app = draft.build(&targets)?;
        let boot = BootConfig::from_application(&app).context("service configuration")?;
        assert!(boot.stop_on_entry);
        assert_eq!(boot.port, Some(0));
        assert_eq!(boot.profiles, ["local", "qa"]);
        let mut reopened = Draft::from_scenario(&targets, &app);
        reopened.use_spring_fields(&app);
        assert!(reopened == draft);
        assert_eq!(reopened.build(&targets)?, app);
        draft.vm = "-Dspring.profiles.active=other".into();
        assert!(draft.build(&targets).is_err());
        draft.vm.clear();
        draft.args = "--server.port=1234".into();
        assert!(draft.build(&targets).is_err());
        draft.args.clear();
        draft.port = "65536".into();
        assert!(draft.build(&targets).is_err());
        Ok(())
    }

    #[test]
    fn java_application_flags_invalid_launch_fields_before_save() -> Result<()> {
        let targets = targets();
        let mut draft = Draft::from_scenario(&targets, targets.first().context("main")?);
        draft.cwd = "../outside".into();
        assert!(draft.build(&targets).is_err());
        draft.cwd.clear();
        draft.vm = "-classpath other".into();
        assert!(draft.build(&targets).is_err());
        draft.vm = "-ea".into();
        draft.env = vec![("FOO".into(), "one".into()), ("FOO".into(), "two".into())];
        assert!(draft.build(&targets).is_err());
        draft.env = vec![("JAVA_HOME".into(), "other".into())];
        assert!(draft.build(&targets).is_err());
        draft.env.clear();
        draft.args = "first \"unfinished".into();
        let error = draft.build(&targets).expect_err("quote").to_string();
        assert!(!error.contains("unfinished"));
        draft.args.clear();
        draft.name = "   ".into();
        assert!(draft.build(&targets).is_err());
        Ok(())
    }

    #[gpui::test]
    async fn java_application_load_failure_keeps_cancel_and_restores_editor(
        cx: &mut TestAppContext,
    ) {
        crate::tests::init_test(cx);
        cx.update(|cx| project::trusted_worktrees::init(Default::default(), cx));
        let fs = project::FakeFs::new(cx.executor());
        fs.insert_tree(util::path!("/app"), json!({"input.txt":"local"}))
            .await;
        let project =
            Project::test_with_worktree_trust(fs, [util::path!("/app").as_ref()], cx).await;
        let window = crate::tests::init_test_workspace(&project, cx).await;
        let workspace = window
            .read_with(cx, |multi, _| multi.workspace().clone())
            .expect("workspace");
        let mut visual = VisualTestContext::from_window(*window, cx);
        visual.dispatch_action(super::super::EditApplication);
        visual.run_until_parked();
        let modal = workspace
            .read_with(&visual, |workspace, cx| {
                workspace.active_modal::<ApplicationEditor>(cx)
            })
            .expect("application dialog");
        modal.read_with(&visual, |editor, _| {
            assert!(editor.error.is_some());
            assert!(editor.state.is_none());
            assert!(!editor.saving);
        });
        visual.dispatch_action(menu::Cancel);
        visual.run_until_parked();
        workspace.read_with(&visual, |workspace, cx| {
            assert!(workspace.active_modal::<ApplicationEditor>(cx).is_none())
        });
    }
}
