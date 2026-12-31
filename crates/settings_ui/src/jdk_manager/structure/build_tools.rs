use super::*;
use project::{
    gradle::{GradleEnvironment, GradleSource},
    maven::{
        MavenStatus, MavenStore,
        environment::{Preview, PreviewInput},
        test_run::TestOutcome,
    },
    trusted_worktrees::WorktreeTrustVersion,
};

#[derive(Clone, PartialEq, Eq)]
pub(super) struct Access {
    pub(super) tree: WorktreeId,
    pub(super) root: Arc<Path>,
    trust: WorktreeTrustVersion,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Build {
    directory: PathBuf,
    gradle: bool,
}

impl Build {
    fn label(&self, root: &Path) -> String {
        let tool = if self.gradle { "Gradle" } else { "Maven" };
        format!("{tool} · {}", safe_path(&self.directory, Some(root)))
    }

    fn initial<'a>(choices: &'a [Self], target: Option<&Path>) -> Option<&'a Self> {
        let Some(path) = target else {
            return choices.first();
        };
        let gradle = match path.file_name().and_then(|name| name.to_str()) {
            Some("pom.xml") => Some(false),
            Some(
                "build.gradle" | "build.gradle.kts" | "settings.gradle" | "settings.gradle.kts",
            ) => Some(true),
            _ => None,
        };
        choices
            .iter()
            .filter(|build| {
                path.starts_with(&build.directory)
                    && gradle.is_none_or(|gradle| build.gradle == gradle)
            })
            .max_by_key(|build| build.directory.components().count())
            .or_else(|| choices.first().filter(|_| gradle.is_none()))
    }
}

enum Inspection {
    Maven(Box<Preview>),
    Gradle(GradleEnvironment),
    Failed(&'static str),
}

#[derive(Default)]
pub(super) struct BuildTools {
    access: Option<Access>,
    selected: Option<Build>,
    choices: Vec<Build>,
    maven: Option<PreviewInput>,
    inspection: Option<Inspection>,
    scan: Option<Task<()>>,
    picker: Option<Task<()>>,
}

impl BuildTools {
    pub(super) fn selected_gradle(&self) -> bool {
        self.selected.as_ref().is_some_and(|build| build.gradle)
    }
}

#[cfg(feature = "test-support")]
impl BuildTools {
    pub(super) fn preview(&self) -> (bool, Option<PathBuf>, bool) {
        (
            self.scan.is_some(),
            self.selected.as_ref().map(|build| build.directory.clone()),
            matches!(
                self.inspection,
                Some(Inspection::Maven(_) | Inspection::Gradle(_))
            ),
        )
    }
}

fn builds(
    index: &Index,
    tree: WorktreeId,
    root: &Path,
    visible: impl Fn(&ProjectPath) -> bool,
    reactor: impl Fn(&Path) -> bool,
) -> Vec<Build> {
    let mut choices = BTreeSet::new();
    let mut settings = BTreeSet::new();
    let mut scripts = BTreeSet::new();
    for (directory, files) in &index.manifests {
        if !directory.starts_with(root) {
            continue;
        }
        for file in files {
            if file.worktree_id != tree || !visible(file) {
                continue;
            }
            match file.path.file_name() {
                Some("pom.xml")
                    if reactor(directory)
                        && !file.path.components().any(|component| {
                            matches!(
                                component,
                                "target" | ".git" | ".m2" | "node_modules" | ".gradle"
                            )
                        }) =>
                {
                    choices.insert(Build {
                        directory: directory.clone(),
                        gradle: false,
                    });
                }
                Some("settings.gradle" | "settings.gradle.kts") => {
                    settings.insert(directory.as_path());
                }
                Some("build.gradle" | "build.gradle.kts") => {
                    scripts.insert(directory.as_path());
                }
                _ => {}
            }
        }
    }
    // Gradle walks up to the nearest settings script before considering a
    // standalone build. A subproject's build script is not another installation.
    scripts.retain(|path| !path.ancestors().any(|parent| settings.contains(parent)));
    choices.extend(settings.into_iter().chain(scripts).map(|directory| Build {
        directory: directory.to_owned(),
        gradle: true,
    }));
    choices.into_iter().collect()
}

impl Access {
    pub(super) fn read(
        project: &Project,
        tree: WorktreeId,
        expected: &Path,
        cx: &App,
    ) -> Option<Self> {
        let handle = project.worktree_for_id(tree, cx)?;
        let folder = handle.read(cx);
        let root = folder.abs_path();
        if !project.is_local()
            || project.is_shared()
            || !folder.is_local()
            || !folder.is_visible()
            || folder.is_single_file()
            || expected != root.as_ref()
        {
            return None;
        }
        let trust = TrustedWorktrees::try_get_global(cx)?
            .read(cx)
            .worktree_trust_version(&project.worktree_store(), tree, cx)?;
        Some(Access { tree, root, trust })
    }

    fn builds(&self, index: &Index, project: &Project, cx: &App) -> Vec<Build> {
        let Some(handle) = project.worktree_for_id(self.tree, cx) else {
            return Vec::new();
        };
        let tree = handle.read(cx);
        let nested = project
            .worktrees(cx)
            .filter(|other| other.read(cx).is_local())
            .map(|other| other.read(cx).abs_path())
            .filter(|path| path.as_ref() != self.root.as_ref() && path.starts_with(&self.root))
            .collect::<Vec<_>>();
        let store = project.maven_store().map(|store| store.read(cx));
        let reactors = store
            .into_iter()
            .flat_map(MavenStore::roots)
            .map(|reactor| reactor.directory.as_path())
            .collect::<BTreeSet<_>>();
        builds(
            index,
            self.tree,
            &self.root,
            |file| {
                let settings = project::WorktreeSettings::get(Some(file.into()), cx);
                !settings.is_path_hidden(&file.path)
                    && !settings.is_path_private(&file.path)
                    && !settings.is_path_excluded(&file.path)
                    && !nested
                        .iter()
                        .any(|path| self.root.join(file.path.as_std_path()).starts_with(path))
                    && file.path.ancestors().all(|path| {
                        tree.entry_for_path(path).is_some_and(|entry| {
                            !entry.is_external
                                && !entry.is_ignored
                                && !entry.is_private
                                && !entry.is_hidden
                                && entry.canonical_path.is_none()
                        })
                    })
            },
            |directory| {
                store.is_none_or(|store| {
                    !store.excluded(directory)
                        && (store.get(directory).is_none() || reactors.contains(directory))
                })
            },
        )
    }
}

fn maven_input(
    project: &Entity<Project>,
    build: &Build,
    access: &Access,
    cx: &mut App,
) -> Option<PreviewInput> {
    project
        .read(cx)
        .maven_preview_input(access.tree, &build.directory, cx)
        .filter(|input| input.root == access.root)
}

impl JdkManager {
    pub(super) fn build_access(&self, cx: &App) -> Option<Access> {
        Access::read(
            self.project.read(cx),
            self.structure.as_ref()?.tree?,
            self.root.as_deref()?,
            cx,
        )
    }

    fn current_build(&self, access: &Access, build: &Build, cx: &App) -> bool {
        self.build_access(cx).as_ref() == Some(access)
            && self.structure.as_ref().is_some_and(|state| {
                state.section == Section::Tools
                    && state.indexing.is_none()
                    && state.tools.access.as_ref() == Some(access)
                    && state.tools.selected.as_ref() == Some(build)
                    && access
                        .builds(&state.index, self.project.read(cx), cx)
                        .contains(build)
            })
    }

    pub(super) fn select_build_tool(
        &mut self,
        directory: PathBuf,
        gradle: bool,
        cx: &mut Context<Self>,
    ) {
        if self.busy() {
            return;
        }
        let access = self.build_access(cx);
        let Some(state) = &mut self.structure else {
            return;
        };
        self.status = None;
        state.section = Section::Tools;
        state.environment.repair = None;
        state.tools = BuildTools {
            access,
            selected: Some(Build { directory, gradle }),
            ..Default::default()
        };
        self.reset_scroll();
        self.refresh_build_tools(cx);
        cx.notify();
    }

    pub(super) fn refresh_maven_build(&mut self, cx: &mut Context<Self>) {
        if self.structure.as_ref().is_some_and(|state| {
            state.section == Section::Tools
                && state
                    .tools
                    .selected
                    .as_ref()
                    .is_none_or(|selected| !selected.gradle)
        }) {
            self.refresh_build_tools(cx);
        }
    }

    pub(in crate::jdk_manager) fn refresh_build_tools(&mut self, cx: &mut Context<Self>) {
        let access = self.build_access(cx);
        let Some(state) = &mut self.structure else {
            return;
        };
        let tools = &mut state.tools;
        if tools.access != access {
            *tools = BuildTools::default();
            cx.notify();
        }
        let Some(access) = access else {
            return;
        };
        if state.section != Section::Tools || state.indexing.is_some() {
            *tools = BuildTools {
                access: Some(access),
                selected: tools.selected.take(),
                ..Default::default()
            };
            return;
        }
        let project = self.project.read(cx);
        let choices = access.builds(&state.index, project, cx);
        // A standalone POM can become a member when Maven finishes importing
        // its parent. Only the imported reactor can establish that ownership.
        let selected = match &tools.selected {
            Some(build) if !build.gradle && !choices.contains(build) => project
                .maven_store()
                .and_then(|store| {
                    store
                        .read(cx)
                        .target_for_pom(&build.directory.join("pom.xml"))
                })
                .and_then(|(reactor, _)| {
                    choices
                        .iter()
                        .find(|choice| !choice.gradle && choice.directory == reactor.directory)
                }),
            Some(build) => Some(build),
            None => Build::initial(&choices, state.selected.as_deref()),
        };
        let Some(build) = selected.filter(|build| choices.contains(build)).cloned() else {
            *tools = BuildTools {
                access: Some(access),
                selected: tools.selected.take(),
                choices,
                ..Default::default()
            };
            cx.notify();
            return;
        };
        tools.choices = choices;
        let same = tools.selected.as_ref() == Some(&build);
        if !same {
            tools.picker = None;
        }
        let input = if build.gradle {
            None
        } else {
            maven_input(&self.project, &build, &access, cx)
        };
        // Console output also notifies MavenStore. Only a changed reactor or
        // environment warrants another background inventory scan.
        if same && input.is_some() && tools.maven == input {
            cx.notify();
            return;
        }
        tools.access = Some(access.clone());
        tools.selected = Some(build.clone());
        tools.maven = input.clone();
        tools.scan = None;
        tools.inspection = None;
        cx.notify();
        let scan = if build.gradle {
            let task = self.project.update(cx, |project, cx| {
                project.gradle_environment(build.directory.clone(), cx)
            });
            let tree = access.tree;
            let directory = build.directory.clone();
            cx.spawn(async move |_, _| match task.await {
                Ok(value) if value.tree == tree && value.root == directory => {
                    Inspection::Gradle(value)
                }
                Err(error) => Inspection::Failed(gradle_error(&error)),
                Ok(_) => {
                    Inspection::Failed(ui::t("The Gradle project changed. Refresh to continue."))
                }
            })
        } else if let Some(input) = input {
            cx.background_spawn(async move { Inspection::Maven(Box::new(input.inspect())) })
        } else {
            tools.inspection = Some(Inspection::Failed(ui::t(
                "Check the POM and save any pending changes before reloading.",
            )));
            return;
        };
        tools.scan = Some(cx.spawn(async move |this, cx| {
            let inspection = scan.await;
            this.update(cx, |this, cx| {
                if !this.current_build(&access, &build, cx) {
                    if this.structure.as_ref().is_some_and(|state| {
                        state.tools.access.as_ref() == Some(&access)
                            && state.tools.selected.as_ref() == Some(&build)
                    }) {
                        this.refresh_build_tools(cx);
                        cx.notify();
                    }
                    return;
                }
                let Some(state) = &mut this.structure else {
                    return;
                };
                if !build.gradle
                    && state.tools.maven != maven_input(&this.project, &build, &access, cx)
                {
                    this.refresh_build_tools(cx);
                    return;
                }
                state.tools.scan = None;
                state.tools.inspection = Some(inspection);
                cx.notify();
            })
            .log_err();
        }));
    }

    fn choose_gradle_home(&mut self, access: Access, build: Build, cx: &mut Context<Self>) {
        if self.saving || !self.current_build(&access, &build, cx) {
            return;
        }
        let Some(state) = &mut self.structure else {
            return;
        };
        if state.tools.picker.is_some() {
            return;
        }
        let selection = cx.prompt_for_paths(PathPromptOptions {
            directories: true,
            files: false,
            multiple: false,
            prompt: Some(ui::t("Select Gradle home").into()),
        });
        state.tools.picker = Some(cx.spawn(async move |this, cx| {
            let result = selection.await;
            this.update(cx, |this, cx| {
                if !this.current_build(&access, &build, cx) {
                    return;
                }
                if let Some(state) = &mut this.structure {
                    state.tools.picker = None;
                }
                cx.notify();
                if this.saving {
                    return;
                }
                match result {
                    Ok(Ok(Some(paths))) => {
                        if let Some(home) = paths.into_iter().next() {
                            this.stage_gradle_home(build.directory, Some(home), cx);
                        }
                    }
                    Ok(Ok(None)) => {}
                    _ => {
                        this.status = Some((
                            ui::t("Could not select a Gradle installation.").into(),
                            Color::Error,
                        ))
                    }
                }
            })
            .log_err();
        }));
        cx.notify();
    }
}

fn gradle_error(error: &anyhow::Error) -> &'static str {
    let message = error.to_string();
    [
        ui::t("Check the Gradle JVM in the JDK manager."),
        ui::t("Gradle requires a trusted, local, unshared worktree."),
        ui::t("Gradle needs regular, unlinked build files."),
        ui::t("Gradle inputs changed. Save your files and refresh the build."),
        ui::t("Multiple Gradle scripts describe the same project. Keep one settings and one build script."),
        ui::t("Open the Gradle settings directory as a trusted worktree."),
    ].into_iter().find(|known| *known == message)
        .unwrap_or(ui::t("Some Gradle data is unavailable."))
}

fn safe_path(path: &Path, relative_to: Option<&Path>) -> String {
    let text = path.to_string_lossy();
    if (!path.is_absolute() && !path.starts_with("~"))
        || text.len() > 4096
        || text.contains(char::is_control)
        || text.contains("://")
        || text.contains(['=', '#'])
        || text.contains('@') && text.contains(':')
    {
        return ui::t("Invalid path").into();
    }
    match relative_to {
        Some(root) => relative(root, path),
        None => text.into_owned(),
    }
}

pub(super) fn installation_path(path: &Path) -> String {
    safe_path(path, None)
}

fn version(value: &str) -> Option<&str> {
    (value.len() <= 64
        && value.starts_with(|letter: char| letter.is_ascii_digit())
        && value
            .bytes()
            .all(|letter| letter.is_ascii_alphanumeric() || b"._+-".contains(&letter)))
    .then_some(value)
}

pub(super) fn field(label: &'static str, value: impl Into<String>, color: Color) -> Div {
    let value = value.into();
    h_flex()
        .w_full()
        .gap_1()
        .flex_none()
        .child(
            div()
                .w(px(178.))
                .flex_none()
                .child(detail(label, Color::Muted).truncate_middle()),
        )
        .child(
            div()
                .id(format!("build-tool-field-{label}"))
                .min_w_0()
                .flex_1()
                .child(detail(value.clone(), color).truncate_middle())
                .tooltip(Tooltip::text(value)),
        )
}

fn gradle_preview(mut view: Div, environment: &GradleEnvironment) -> Div {
    let (wrapper, source) = match environment.source {
        GradleSource::Wrapper => (ui::t("Available"), ui::t("Gradle Wrapper")),
        GradleSource::IncompleteWrapper => (ui::t("Unavailable"), ui::t("Gradle Wrapper")),
        GradleSource::Configured => (ui::t("Missing"), ui::t("Configured")),
        GradleSource::Environment => (ui::t("Missing"), "GRADLE_HOME"),
        GradleSource::Path => (ui::t("Missing"), "PATH"),
        GradleSource::Missing => (ui::t("Missing"), ui::t("Automatic")),
    };
    view = view.child(field(ui::t("Gradle Wrapper"), wrapper, Color::Default));
    if let Some(executable) = &environment.executable {
        view = view.child(field(
            ui::t("Executable"),
            format!("{source} · {}", installation_path(executable)),
            Color::Default,
        ));
    } else if environment.source == GradleSource::IncompleteWrapper {
        view = view.child(detail(
            ui::t("Incomplete Gradle Wrapper. Restore the script, JAR and properties together."),
            Color::Warning,
        ));
    } else {
        view = view
            .child(field(
                ui::t("Executable"),
                format!("{source} · {}", ui::t("Unavailable")),
                Color::Warning,
            ))
            .child(detail(
                ui::t("Configure a local Gradle installation, add a Wrapper or check PATH."),
                Color::Warning,
            ));
    }
    view.child(field(
        ui::t("Gradle launcher JDK"),
        environment
            .launcher_jdk
            .as_deref()
            .map(installation_path)
            .unwrap_or_else(|| ui::t("Automatic").into()),
        Color::Default,
    ))
}

fn maven_preview(
    mut view: Div,
    input: &PreviewInput,
    preview: &Preview,
    tree: &project::Worktree,
) -> Div {
    let home = "maven.home";
    let failed = preview.errors.contains(&home);
    let source = preview.source.map(ui::t).unwrap_or(ui::t("Unavailable"));
    let wrapper = matches!(preview.source, Some("Maven Wrapper" | "Wrapper cache"));
    let disabled =
        input.config.use_wrapper == Some(false) && input.config.require_wrapper != Some(true);
    let mut incomplete = false;
    let state = if disabled {
        ui::t("Disabled")
    } else if failed || wrapper {
        let script = if cfg!(windows) { "mvnw.cmd" } else { "mvnw" };
        let exists = |path: PathBuf| {
            RelPath::new(&path, tree.path_style())
                .ok()
                .and_then(|path| tree.entry_for_path(&path))
                .is_some_and(|entry| {
                    !entry.is_external && !entry.is_private && !entry.is_hidden && !entry.is_ignored
                })
        };
        let markers = input
            .directory
            .strip_prefix(&input.root)
            .ok()
            .and_then(|directory| {
                directory.ancestors().find_map(|parent| {
                    let launcher = exists(parent.join(script));
                    let properties = exists(parent.join(".mvn/wrapper/maven-wrapper.properties"));
                    (launcher || properties).then_some((launcher, properties))
                })
            });
        incomplete = markers.is_some_and(|(launcher, properties)| launcher != properties);
        if wrapper && !incomplete {
            ui::t("Available")
        } else if markers.is_some() {
            ui::t("Unavailable")
        } else {
            ui::t("Missing")
        }
    } else {
        ui::t("Missing")
    };
    view = view.child(field(ui::t("Maven Wrapper"), state, Color::Default));
    let path = preview.paths.get(home).map(PathBuf::as_path).or_else(|| {
        input
            .config
            .home
            .as_deref()
            .map(Path::new)
            .filter(|path| path.is_absolute() || path.starts_with("~"))
    });
    let source = if !wrapper && input.config.home.is_some() {
        ui::t("Configured")
    } else {
        source
    };
    let mut installation = source.to_owned();
    if let Some(release) = preview.version.as_deref().and_then(version) {
        installation.push_str(&format!(" {release}"));
    }
    if let Some(path) = path {
        installation.push_str(&format!(" · {}", installation_path(path)));
    }
    let label = if preview.source == Some("Maven Wrapper") {
        ui::t("Executable")
    } else {
        ui::t("Maven home")
    };
    view = view.child(field(
        label,
        installation,
        if failed {
            Color::Warning
        } else {
            Color::Default
        },
    ));
    for (key, label) in [
        ("maven.importer_java_home", ui::t("Maven importer JDK")),
        ("maven.runner_java_home", ui::t("Maven runner JDK")),
    ] {
        let invalid = preview.errors.contains(&key);
        let path = preview
            .paths
            .get(key)
            .map(|path| installation_path(path))
            .unwrap_or_else(|| {
                if invalid {
                    ui::t("JDK unavailable")
                } else {
                    ui::t("Automatic")
                }
                .to_owned()
            });
        view = view.child(field(
            label,
            path,
            if invalid {
                Color::Warning
            } else {
                Color::Default
            },
        ));
    }
    if incomplete || !preview.errors.is_empty() {
        view = view.child(detail(
            if incomplete {
                ui::t("Incomplete Maven Wrapper. Restore the script and properties together.")
            } else if failed {
                ui::t("Maven unavailable. Check the installation or Wrapper.")
            } else {
                ui::t("Incomplete Maven paths")
            },
            Color::Warning,
        ));
    }
    view
}

fn imported(mut view: Div, build: &Build, access: &Access, project: &Project, cx: &App) -> Div {
    let missing = field(ui::t("Last import"), ui::t("Not imported"), Color::Muted);
    if build.gradle {
        let Some(model) = project
            .gradle_project_for_path(&build.directory)
            .filter(|model| model.tree == access.tree && model.root == build.directory)
        else {
            return view.child(missing);
        };
        if !project.gradle_is_current(model, cx) {
            return view.child(field(
                ui::t("Last import"),
                ui::t("Outdated model"),
                Color::Warning,
            ));
        }
        let (status, color) = if model.incomplete {
            (ui::t("Some Gradle data is unavailable."), Color::Warning)
        } else {
            (ui::t("Ready"), Color::Success)
        };
        let release = version(&model.gradle_version).unwrap_or(ui::t("Version not reported"));
        return view
            .child(field(
                ui::t("Last import"),
                format!("{status} · Gradle {release}"),
                color,
            ))
            .child(field(
                ui::t("Gradle JVM"),
                format!(
                    "{} · {}",
                    model.jvm_version,
                    installation_path(&model.jvm_home)
                ),
                Color::Default,
            ));
    }
    let Some(reactor) = project
        .maven_store()
        .and_then(|store| store.read(cx).get(&build.directory))
    else {
        return view.child(missing);
    };
    let is_runner = reactor
        .build
        .as_ref()
        .is_some_and(|build| build.goals.is_some());
    let (status, color) = match &reactor.status {
        MavenStatus::Restricted => {
            return view.child(detail(ui::t("Restricted Mode"), Color::Warning));
        }
        MavenStatus::Syncing => (ui::t("Syncing Maven project…"), Color::Accent),
        MavenStatus::Failed(_) if !is_runner && (reactor.stale || reactor.model.is_none()) => {
            (ui::t("Sync failed"), Color::Error)
        }
        MavenStatus::Cancelled if !is_runner && (reactor.stale || reactor.model.is_none()) => {
            (ui::t("Cancelled"), Color::Warning)
        }
        _ if reactor.stale => (ui::t("Outdated model"), Color::Warning),
        _ if reactor.model.is_none() => (ui::t("Not imported"), Color::Muted),
        _ => (ui::t("Ready"), Color::Success),
    };
    let release = reactor.version.as_deref().and_then(version);
    let imported = release
        .filter(|_| !is_runner)
        .map(|release| format!("{status} · Maven {release}"))
        .unwrap_or_else(|| status.into());
    view = view.child(field(ui::t("Last import"), imported, color));
    if is_runner {
        let (status, color) = match &reactor.status {
            MavenStatus::Running(_) => (ui::t("Running"), Color::Accent),
            MavenStatus::Failed(_) => (ui::t("Maven build failed"), Color::Error),
            MavenStatus::Cancelled => (ui::t("Cancelled"), Color::Muted),
            MavenStatus::Succeeded => (ui::t("Build succeeded"), Color::Success),
            MavenStatus::Tested(TestOutcome::Passed) => (ui::t("Tests passed"), Color::Success),
            MavenStatus::Tested(TestOutcome::Failed) => (ui::t("Tests failed"), Color::Error),
            MavenStatus::Tested(outcome) => (outcome.label(), Color::Warning),
            _ => (ui::t("Not reported"), Color::Muted),
        };
        let runner = release
            .map(|release| format!("{status} · Maven {release}"))
            .unwrap_or_else(|| status.into());
        view = view.child(field(ui::t("Maven runner"), runner, color));
    }
    for (label, jvm) in [
        (ui::t("Maven importer JVM"), &reactor.importer_java_version),
        (ui::t("Maven runner JVM"), &reactor.runner_java_version),
    ] {
        if let Some(release) = jvm.as_deref().and_then(version) {
            view = view.child(field(label, release, Color::Default));
        }
    }
    view
}

fn maven_import_ready(preview: &Preview) -> bool {
    preview.paths.contains_key("maven.home")
        && preview
            .errors
            .iter()
            .all(|key| *key == "maven.runner_java_home")
}

impl JdkManager {
    fn can_reload_build(&self, build: &Build, cx: &App) -> bool {
        let Some(state) = &self.structure else {
            return false;
        };
        let tools = &state.tools;
        if self.saving
            || state.environment.busy.is_some()
            || self.settings_modified()
            || tools.scan.is_some()
            || tools.picker.is_some()
        {
            return false;
        }
        if build.gradle {
            return matches!(&tools.inspection, Some(Inspection::Gradle(environment)) if environment.executable.is_some());
        }
        let store = self
            .project
            .read(cx)
            .maven_store()
            .map(|store| store.read(cx));
        if store.is_some_and(|store| store.running().is_some() || store.excluded(&build.directory))
        {
            return false;
        }
        store.is_none_or(|store| {
            store.enabled()
                && store
                    .get(&build.directory)
                    .is_none_or(|reactor| reactor.status != MavenStatus::Restricted)
        }) && matches!(&tools.inspection, Some(Inspection::Maven(preview)) if maven_import_ready(preview))
    }

    pub(super) fn render_build_tools(
        &self,
        root: &Path,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let mut view = v_flex()
            .w_full()
            .min_w_0()
            .flex_none()
            .gap_1()
            .pb_2()
            .border_b_1()
            .border_color(cx.theme().colors().border_variant);
        let Some(state) = &self.structure else {
            return view;
        };
        let tools = &state.tools;
        if state.indexing.is_some() {
            return div();
        }
        let Some(access) = self
            .build_access(cx)
            .filter(|access| access.root.as_ref() == root)
        else {
            return view.child(detail(ui::t("Restricted Mode"), Color::Warning));
        };
        if tools.access.as_ref() != Some(&access) || tools.choices.is_empty() {
            return view.child(detail(
                ui::t("No Maven or Gradle builds found."),
                Color::Muted,
            ));
        }
        let selected = tools
            .selected
            .as_ref()
            .filter(|build| tools.choices.contains(build));
        let options = tools
            .choices
            .iter()
            .map(|build| (build.label(root), Some(build) == selected, build.clone()));
        let picker = menu(options, window, cx, {
            let access = access.clone();
            move |this, build, _, cx| {
                if !this.busy()
                    && this.build_access(cx).as_ref() == Some(&access)
                    && this.structure.as_ref().is_some_and(|state| {
                        state.section == Section::Tools
                            && state.indexing.is_none()
                            && state.tools.choices.contains(&build)
                    })
                {
                    this.select_build_tool(build.directory, build.gradle, cx);
                }
            }
        });
        let display = selected
            .map(|build| build.label(root))
            .unwrap_or_else(|| ui::t("Choose a build root").into());
        let control =
            dropdown("structure-build", ui::t("Build root"), display, picker).disabled(self.busy());
        let row = setting_row(ui::t("Build root"), control, window);
        view = view.child(self.focus_row("structure-build-root", row, window, cx));
        let Some(build) = selected else { return view };
        let project = self.project.read(cx);
        let mut home = None;
        let restricted = !build.gradle
            && project
                .maven_store()
                .and_then(|store| store.read(cx).get(&build.directory))
                .is_some_and(|reactor| reactor.status == MavenStatus::Restricted);
        if restricted {
            view = view.child(detail(ui::t("Restricted Mode"), Color::Warning));
        } else if tools.scan.is_some() {
            view = view.child(LoadingLabel::new(ui::t("Checking build tools")));
        } else {
            match &tools.inspection {
                Some(Inspection::Maven(preview)) => {
                    if let Some(input) = &tools.maven
                        && let Some(tree) = project.worktree_for_id(access.tree, cx)
                    {
                        view = maven_preview(view, input, preview, tree.read(cx));
                    }
                }
                Some(Inspection::Gradle(environment)) => {
                    view = gradle_preview(view, environment);
                    home = environment.configured.as_deref();
                }
                Some(Inspection::Failed(message)) => {
                    view = view.child(detail(*message, Color::Warning));
                }
                None => {}
            }
        }
        let draft = self.gradle_draft(&build.directory);
        let home = draft.unwrap_or(home);
        if build.gradle && (draft.is_some() || home.is_some()) {
            let value = home
                .map(installation_path)
                .unwrap_or_else(|| ui::t("Automatic").into());
            view = view.child(field(
                ui::t("Gradle installation"),
                value,
                if draft.is_some() {
                    Color::Modified
                } else {
                    Color::Default
                },
            ));
        }
        if !restricted {
            view = if build.gradle || tools.maven.is_some() {
                imported(view, build, &access, project, cx)
            } else {
                view.child(field(
                    ui::t("Last import"),
                    ui::t("Not imported"),
                    Color::Muted,
                ))
            };
        }
        let disabled = self.busy() || tools.picker.is_some();
        let mut actions = h_flex().w_full().gap_1().flex_wrap();
        if build.gradle {
            let access = access.clone();
            let build = build.clone();
            actions = actions.child(
                Button::new(
                    "structure-gradle-home",
                    ui::t("Choose Gradle installation…"),
                )
                .start_icon(Icon::new(IconName::FolderOpen).size(IconSize::Small))
                .tab_index(0isize)
                .disabled(disabled)
                .on_click(cx.listener({
                    let access = access.clone();
                    let build = build.clone();
                    move |this, _, _, cx| this.choose_gradle_home(access.clone(), build.clone(), cx)
                })),
            );
            if home.is_some() {
                actions = actions.child(
                    Button::new(
                        "structure-gradle-automatic",
                        ui::t("Use automatic detection"),
                    )
                    .tab_index(0isize)
                    .disabled(disabled)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if !this.saving && this.current_build(&access, &build, cx) {
                            this.stage_gradle_home(build.directory.clone(), None, cx);
                        }
                    })),
                );
            }
        } else {
            let access = access.clone();
            let build = build.clone();
            actions = actions.child(
                Button::new("structure-maven-settings", ui::t("Maven settings"))
                    .end_icon(Icon::new(IconName::ArrowUpRight).size(IconSize::Small))
                    .tab_index(0isize)
                    .disabled(disabled)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if !this.saving && this.current_build(&access, &build, cx) {
                            this.open_maven_settings(build.directory.clone(), cx);
                        }
                    })),
            );
        }
        let build = build.clone();
        actions = actions.child(
            Button::new("structure-build-reload", ui::t("Reload"))
                .style(ButtonStyle::Outlined)
                .tab_index(0isize)
                .disabled(!self.can_reload_build(&build, cx))
                .on_click(cx.listener(move |this, _, window, cx| {
                    if !this.current_build(&access, &build, cx)
                        || !this.can_reload_build(&build, cx)
                    {
                        return;
                    }
                    if !build.gradle
                        && this.structure.as_ref().is_some_and(|state| {
                            state.tools.maven != maven_input(&this.project, &build, &access, cx)
                        })
                    {
                        this.refresh_build_tools(cx);
                        return;
                    }
                    this.reload_build(build.directory.clone(), build.gradle, window, cx);
                })),
        );
        view.child(self.focus_row("structure-build-actions", actions, window, cx))
            .when(self.settings_modified(), |view| {
                view.child(detail(
                    ui::t("Apply changes before reloading."),
                    Color::Muted,
                ))
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::TestAppContext;
    use project::trusted_worktrees::{self, PathTrust};

    #[test]
    fn build_roots_keep_independent_reactors_and_nearest_gradle_settings() {
        let root = Path::new(util::path!("/workspace"));
        let tree = WorktreeId::from_usize(1);
        let mut index = Index::default();
        for name in [
            "pom.xml",
            "api/pom.xml",
            "nested/pom.xml",
            "nested/settings.gradle",
            "nested/build.gradle",
            "nested/api/build.gradle.kts",
            "nested/included/settings.gradle.kts",
            "nested/included/api/build.gradle",
            "standalone/build.gradle",
            "target/pom.xml",
            "hidden/build.gradle",
            "other/pom.xml",
        ] {
            let path = RelPath::from_unix_str(name).expect("test manifest");
            let directory = root.join(path.parent().expect("test directory").as_std_path());
            let worktree_id = if name == "other/pom.xml" {
                WorktreeId::from_usize(2)
            } else {
                tree
            };
            index
                .manifests
                .entry(directory)
                .or_default()
                .push(ProjectPath {
                    worktree_id,
                    path: path.into(),
                });
        }
        let choices = builds(
            &index,
            tree,
            root,
            |file| !file.path.as_unix_str().starts_with("hidden/"),
            |directory| directory != root.join("api"),
        );
        let expected = [
            ("", false),
            ("nested", false),
            ("nested", true),
            ("nested/included", true),
            ("standalone", true),
        ]
        .map(|(directory, gradle)| Build {
            directory: root.join(directory),
            gradle,
        });
        assert_eq!(choices, expected);
        for (manifest, gradle) in [
            ("nested/pom.xml", false),
            ("nested/api/build.gradle.kts", true),
        ] {
            let selected =
                Build::initial(&choices, Some(&root.join(manifest))).expect("file owner");
            assert_eq!(selected.directory, root.join("nested"));
            assert_eq!(selected.gradle, gradle);
        }
    }

    #[test]
    fn maven_import_does_not_require_a_working_runner() {
        let mut preview = Preview::default();
        assert!(!maven_import_ready(&preview));
        preview.paths.insert("maven.home", PathBuf::from("maven"));
        preview.errors.push("maven.runner_java_home");
        assert!(maven_import_ready(&preview));
        for key in ["maven.home", "maven.importer_java_home", "maven.settings"] {
            preview.errors = vec![key];
            assert!(!maven_import_ready(&preview));
        }
    }

    #[test]
    fn build_details_filter_paths_versions_and_process_errors() {
        for invalid in ["https://example.invalid/", "bad\npath", "setting=value"] {
            assert_eq!(installation_path(Path::new(invalid)), ui::t("Invalid path"));
            assert!(version(invalid).is_none());
        }
        assert_eq!(version("17.0.18+8"), Some("17.0.18+8"));
        assert_eq!(version("8.14-rc-1"), Some("8.14-rc-1"));
        assert!(version("8.14;unexpected").is_none());
        let error = anyhow::anyhow!("unfiltered diagnostic");
        assert_eq!(
            gradle_error(&error),
            ui::t("Some Gradle data is unavailable.")
        );
    }

    #[gpui::test]
    async fn selecting_a_sibling_from_problems_clears_the_previous_build_result(
        cx: &mut TestAppContext,
    ) {
        let (project, fs) = crate::jdk_manager::tests::project(cx).await;
        let root = Path::new(util::path!("/project"));
        fs.insert_tree(
            root,
            serde_json::json!({
                "one":{"pom.xml":"<project/>"},
                "two":{"pom.xml":"<project/>"}
            }),
        )
        .await;
        let target = project.read_with(cx, |project, cx| project.find_project_path(root, cx));
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project, window, cx));
        workspace.update_in(cx, |workspace, window, cx| {
            open_structure(
                workspace,
                &OpenProjectStructure {
                    target,
                    ..Default::default()
                },
                window,
                cx,
            );
        });
        cx.run_until_parked();
        let handle = cx
            .update(|_, cx| {
                cx.windows()
                    .into_iter()
                    .find_map(|window| window.downcast::<JdkManager>())
            })
            .expect("project structure");
        handle
            .update(cx, |manager, _, cx| {
                manager.select_build_tool(root.join("one"), false, cx);
                let state = manager.structure.as_mut().expect("structure");
                state.environment.busy = Some(environment::Operation::Import);
                manager.select_build_tool(root.join("two"), false, cx);
                let state = manager.structure.as_mut().expect("structure");
                assert_eq!(
                    state.tools.selected.as_ref().expect("busy root").directory,
                    root.join("one")
                );
                state.environment.busy = None;
                state.section = Section::Problems;
                manager.status = Some((ui::t("Project model reloaded.").into(), Color::Success));
                manager.select_build_tool(root.join("two"), false, cx);
                let state = manager.structure.as_ref().expect("structure");
                assert_eq!(
                    state.tools.selected.as_ref().expect("next root").directory,
                    root.join("two")
                );
                assert!(
                    manager.status.is_none(),
                    "another reactor's result is still visible"
                );
            })
            .expect("switch projects");
    }

    #[gpui::test]
    async fn build_access_expires_on_restriction_even_after_trusting_again(
        cx: &mut TestAppContext,
    ) {
        cx.update(|cx| {
            let settings = SettingsStore::test(cx);
            cx.set_global(settings);
            trusted_worktrees::init(Default::default(), cx);
        });
        let fs = fs::FakeFs::new(cx.executor());
        let root = Path::new(util::path!("/build"));
        fs.insert_tree(root, serde_json::json!({"pom.xml": "<project/>"}))
            .await;
        let project = Project::test_with_worktree_trust(fs, [root], cx).await;
        let (tree, store, trust) = project.read_with(cx, |project, cx| {
            (
                project
                    .find_project_path(root, cx)
                    .expect("project")
                    .worktree_id,
                project.worktree_store(),
                TrustedWorktrees::try_get_global(cx).expect("trust store"),
            )
        });
        let read = |cx: &mut TestAppContext| {
            project.read_with(cx, |project, cx| Access::read(project, tree, root, cx))
        };
        let paths = || collections::HashSet::from_iter([PathTrust::Worktree(tree)]);
        assert!(read(cx).is_none());
        trust.update(cx, |trust, cx| trust.trust(&store, paths(), cx));
        let initial = read(cx).expect("trusted project");
        project.read_with(cx, |project, cx| {
            assert!(Access::read(project, tree, &root.join("other"), cx).is_none());
            let manifest = project
                .find_project_path(root.join("pom.xml"), cx)
                .expect("POM");
            let mut index = Index::default();
            index.manifests.insert(root.to_owned(), vec![manifest]);
            assert_eq!(
                initial.builds(&index, project, cx),
                [Build {
                    directory: root.to_owned(),
                    gradle: false,
                }]
            );
            assert!(project.maven_store().is_none());
        });
        trust.update(cx, |trust, cx| {
            trust.restrict(store.downgrade(), paths(), cx)
        });
        assert!(read(cx).is_none());
        trust.update(cx, |trust, cx| trust.trust(&store, paths(), cx));
        assert!(read(cx).is_some_and(|access| access != initial));
    }
}
