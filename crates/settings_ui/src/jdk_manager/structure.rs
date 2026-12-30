mod build_tools;
mod environment;
mod model;
pub(crate) use environment::{apply_installations, observe_service_failures};

use super::*;
use anyhow::Context as _;
use gpui::{AnyWindowHandle, ClipboardItem, WeakEntity, WindowBounds, WindowOptions, size};
use model::{Index, Model, Module, relative};
use platform_title_bar::PlatformTitleBar;
use project::maven::directory_edit::{self, Role as DirectoryRole};
use project::{ProjectPath, WorktreeId, trusted_worktrees::TrustedWorktrees};
use settings::Settings as _;
use ui::ButtonLike;
use util::rel_path::RelPath;
use workspace::OpenProjectStructure;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Section {
    Project,
    Modules,
    Libraries,
    Tools,
    Installed,
    Download,
    Problems,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tab {
    Sources,
    Paths,
    Dependencies,
    Sdk,
}

const SECTIONS: [(Section, IconName, &str); 7] = [
    (Section::Project, IconName::Folder, "Project"),
    (Section::Modules, IconName::FileTree, "Modules"),
    (Section::Libraries, IconName::Book, "Libraries"),
    (Section::Tools, IconName::Settings, "Build tools"),
    (Section::Installed, IconName::Blocks, "Installed JDKs"),
    (Section::Download, IconName::Download, "Download JDK"),
    (Section::Problems, IconName::Warning, "Problems"),
];

#[cfg(feature = "test-support")]
pub(crate) struct PreviewSize(pub gpui::Size<Pixels>);

#[cfg(feature = "test-support")]
impl gpui::Global for PreviewSize {}

pub(crate) fn preview_size(_cx: &App) -> Option<gpui::Size<Pixels>> {
    #[cfg(feature = "test-support")]
    if let Some(size) = _cx.try_global::<PreviewSize>() {
        return Some(size.0);
    }
    None
}

#[cfg(feature = "test-support")]
#[derive(Debug)]
pub struct ProjectStructurePreview {
    pub section: &'static str,
    pub loading: bool,
    pub dirty: bool,
    pub build: Option<PathBuf>,
    pub inspected: bool,
    pub repair: Option<JdkRole>,
    pub installed: usize,
}

#[cfg(feature = "test-support")]
impl ProjectStructurePreview {
    pub fn read(handle: AnyWindowHandle, cx: &App) -> Option<Self> {
        let manager = handle.downcast::<JdkManager>()?.read(cx).ok()?;
        let state = manager.structure.as_ref()?;
        let (scanning, build, inspected) = state.tools.preview();
        let (_, _, section) = SECTIONS
            .iter()
            .find(|(section, _, _)| *section == state.section)?;
        Some(Self {
            section,
            loading: scanning
                || state.indexing.is_some()
                || manager.scan.is_some()
                || manager.saving,
            dirty: manager.settings_modified(),
            build,
            inspected,
            repair: state.environment.repair,
            installed: manager.installations().len(),
        })
    }
}

fn row(label: impl Into<SharedString>, value: impl Into<SharedString>) -> Div {
    h_flex()
        .w_full()
        .flex_none()
        .gap_2()
        .py_1()
        .child(
            div()
                .w(px(174.))
                .flex_none()
                .child(Label::new(label).alpha(0.86).truncate_middle()),
        )
        .child(Label::new(value).flex_1().truncate_middle())
}

fn path_row(id: usize, label: impl Into<SharedString>, path: &Path, root: &Path) -> Div {
    let full = path.display().to_string();
    row(label, relative(root, path)).child(
        IconButton::new(("copy-structure-path", id), IconName::Copy)
            .tab_index(0isize)
            .aria_label(ui::t("Copy path"))
            .tooltip(Tooltip::text(format!("{} · {full}", ui::t("Copy path"))))
            .on_click(move |_, _, cx| {
                cx.write_to_clipboard(ClipboardItem::new_string(full.clone()))
            }),
    )
}

fn navigation(
    id: impl Into<ElementId>,
    label: String,
    icon: IconName,
    selected: bool,
) -> ButtonLike {
    ButtonLike::new(id)
        .tab_index(0isize)
        .aria_label(label.clone())
        .size(ButtonSize::Medium)
        .toggle_state(selected)
        .selected_style(ButtonStyle::Filled)
        .child(
            h_flex()
                .w_full()
                .gap_2()
                .overflow_hidden()
                .child(Icon::new(icon).size(IconSize::Small).color(if selected {
                    Color::Accent
                } else {
                    Color::Muted
                }))
                .child(Label::new(label).truncate().flex_1()),
        )
}

fn scope_for(root: &Path, directory: &Path) -> Scope {
    Scope {
        root: root.to_owned(),
        module: (directory != root).then(|| directory.to_owned()),
        run: None,
    }
}

fn check_directory_target(
    project: &Project,
    pom: &ProjectPath,
    folder: &ProjectPath,
    cx: &mut App,
) -> Result<()> {
    let denied =
        ui::t("Choose a writable, trusted local Maven project and a folder inside its module.");
    ensure!(
        project.is_local()
            && !project.is_shared()
            && !project.is_read_only(cx)
            && pom.worktree_id == folder.worktree_id
            && pom.path.file_name() == Some("pom.xml"),
        denied
    );
    let store = project.worktree_store();
    ensure!(
        TrustedWorktrees::try_get_global(cx).is_some_and(
            |trust| trust.update(cx, |trust, cx| trust.can_trust(&store, pom.worktree_id, cx))
        ),
        denied
    );
    let tree = project
        .worktree_for_id(pom.worktree_id, cx)
        .context(denied)?;
    let tree = tree.read(cx);
    ensure!(
        tree.is_local() && tree.is_visible() && !tree.is_single_file(),
        denied
    );
    for target in [pom, folder] {
        let settings = project::WorktreeSettings::get(Some(target.into()), cx);
        ensure!(
            !settings.is_path_read_only(&target.path)
                && !settings.is_path_hidden(&target.path)
                && !settings.is_path_private(&target.path)
                && !settings.is_path_excluded(&target.path)
                && target.path.ancestors().all(|ancestor| tree
                    .entry_for_path(ancestor)
                    .is_some_and(|entry| !entry.is_external
                        && !entry.is_private
                        && !entry.is_ignored
                        && !entry.is_hidden
                        && entry.canonical_path.is_none())),
            denied
        );
    }
    let module = pom.path.parent().context(denied)?;
    ensure!(
        tree.entry_for_path(&pom.path)
            .is_some_and(|entry| entry.is_file())
            && tree
                .entry_for_path(&folder.path)
                .is_some_and(|entry| entry.is_dir())
            && folder.path.as_std_path().starts_with(module.as_std_path())
            && folder.path.as_ref() != module
            && directory_edit::module_pom(tree, &folder.path).as_ref() == Some(pom),
        denied
    );
    Ok(())
}

fn import_hint() -> Label {
    detail(
        ui::t("Open a Java file or sync the build to load the project model."),
        Color::Muted,
    )
}

const PAGE_SIZE: usize = 60;

pub(super) struct Structure {
    pub saved: JdkSettingsContent,
    owner: WeakEntity<Workspace>,
    original: AnyWindowHandle,
    title_bar: Option<Entity<PlatformTitleBar>>,
    tree: Option<WorktreeId>,
    selected: Option<PathBuf>,
    section: Section,
    tab: Tab,
    search: Entity<InputField>,
    index: Index,
    tools: build_tools::BuildTools,
    environment: environment::State,
    indexing: Option<Task<()>>,
    modules_scroll: ScrollHandle,
    page: usize,
}

pub(crate) fn open_structure(
    workspace: &mut Workspace,
    action: &OpenProjectStructure,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    open_target(workspace, action, None, window, cx)
}

fn open_target(
    workspace: &mut Workspace,
    action: &OpenProjectStructure,
    repair: Option<JdkRole>,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let project = workspace.project().clone();
    let original = window.window_handle();
    let owner = cx.entity();
    let target = action
        .target
        .clone()
        .or_else(|| workspace.active_project_path(cx));
    let context = action.target.is_some();
    let role = action.directory_role;
    cx.defer(move |cx| {
        for handle in cx
            .windows()
            .into_iter()
            .filter_map(|window| window.downcast::<JdkManager>())
        {
            if handle
                .update(cx, |manager, window, cx| {
                    if manager
                        .structure
                        .as_ref()
                        .is_none_or(|state| state.owner != owner.downgrade())
                    {
                        return false;
                    }
                    if preview_size(cx).is_none() {
                        window.activate_window();
                    }
                    manager.locate(target.clone(), context, role, window, cx);
                    manager.locate_service(repair, target.as_ref(), cx);
                    true
                })
                .log_err()
                == Some(true)
            {
                return;
            }
        }
        let display_id = cx.active_display().map(|display| display.id());
        let preview = preview_size(cx);
        let open = cx.open_window(
            WindowOptions {
                titlebar: Some(gpui::TitlebarOptions {
                    title: Some(ui::t("Project Structure").into()),
                    appears_transparent: true,
                    traffic_light_position: Some(gpui::point(px(12.), px(12.))),
                }),
                focus: preview.is_none(),
                show: preview.is_none(),
                window_bounds: Some(WindowBounds::centered(
                    display_id,
                    preview.unwrap_or_else(|| size(px(1060.), px(710.))),
                    cx,
                )),
                window_min_size: Some(size(px(560.), px(360.))),
                window_decorations: Some(gpui::WindowDecorations::Client),
                window_background: cx.theme().window_background_appearance(),
                app_id: release_channel::ReleaseChannel::try_global(cx)
                    .map(|channel| channel.app_id().to_owned()),
                display_id,
                ..Default::default()
            },
            move |window, cx| {
                cx.new(|cx| {
                    let mut manager = JdkManager::new(project, window, cx);
                    let search = cx.new(|cx| {
                        InputField::new(window, cx, ui::t("Filter modules or libraries"))
                            .tab_index(0)
                    });
                    let weak = cx.weak_entity();
                    search
                        .read(cx)
                        .editor()
                        .clone()
                        .subscribe(
                            Box::new(move |_, _, cx| {
                                weak.update(cx, |manager: &mut JdkManager, cx| {
                                    manager.reset_scroll();
                                    cx.notify();
                                })
                                .log_err();
                            }),
                            window,
                            cx,
                        )
                        .detach();
                    manager.structure = Some(Structure {
                        tools: Default::default(),
                        environment: Default::default(),
                        saved: manager.settings.clone(),
                        owner: owner.downgrade(),
                        original,
                        title_bar: (!cfg!(target_os = "macos"))
                            .then(|| cx.new(|cx| PlatformTitleBar::new("structure-title", cx))),
                        tree: None,
                        selected: None,
                        section: Section::Project,
                        tab: Tab::Sources,
                        search,
                        index: Index::default(),
                        indexing: None,
                        modules_scroll: ScrollHandle::new(),
                        page: 0,
                    });
                    cx.observe_release_in(&owner, window, |_, _, window, _| window.remove_window())
                        .detach();
                    cx.subscribe(&manager.project, |this, _, event, cx| {
                        if let project::Event::WorktreeUpdatedEntries(id, changes) = event
                            && this
                                .structure
                                .as_ref()
                                .is_some_and(|state| state.tree == Some(*id))
                            && changes.iter().any(|(path, _, change)| {
                                model::manifest(path.file_name())
                                    || matches!(
                                        path.file_name(),
                                        Some(
                                            "gradlew"
                                                | "gradlew.bat"
                                                | "gradle-wrapper.jar"
                                                | "gradle-wrapper.properties"
                                                | "gradle.properties"
                                                | "mvnw"
                                                | "mvnw.cmd"
                                                | "maven-wrapper.properties"
                                                | "maven.config"
                                                | ".gitignore"
                                        )
                                    )
                                    || (path.extension() == Some("java")
                                        && *change != project::PathChange::Updated)
                            })
                        {
                            this.index(cx);
                        }
                    })
                    .detach();
                    manager.observe_environment(cx);
                    let weak = cx.weak_entity();
                    window.on_window_should_close(cx, move |window, cx| {
                        weak.update(cx, |this, cx| this.can_close(window, cx))
                            .unwrap_or(true)
                    });
                    manager.locate(target.clone(), context, role, window, cx);
                    manager.locate_service(repair, target.as_ref(), cx);
                    window.focus(&manager.focus, cx);
                    manager
                })
            },
        );
        cx.spawn(async move |_| open.await.map(|_| ()))
            .detach_and_log_err(cx);
    });
}

impl JdkManager {
    fn add_sdk_issues(&self, root: &Path, model: &mut Model) {
        let check = |role, directory: Option<&Path>| {
            let selected = resolve_jdk(&self.settings, root, directory, role, None);
            let path = selected.home?;
            let issue = match self.installation(&path) {
                Some(installation) => {
                    conflict_message(installation, role, selected.language_level)?
                }
                None if self.scan.is_none() => {
                    format!("{} · {}", ui::t("JDK unavailable"), path.display())
                }
                None => return None,
            };
            Some(format!(
                "{} · {issue}",
                role_name(role, directory.is_some())
            ))
        };
        for role in [
            JdkRole::Project,
            JdkRole::Compiler,
            JdkRole::Jdtls,
            JdkRole::Spring,
            JdkRole::MavenImporter,
            JdkRole::MavenRunner,
            JdkRole::MavenToolchain,
            JdkRole::Gradle,
        ] {
            if let Some(message) = check(role, None) {
                let section = match role {
                    JdkRole::Project | JdkRole::Compiler => Section::Project,
                    _ => Section::Tools,
                };
                model.sdk_issues.push((None, message, section, role));
            }
        }
        for directory in model.modules.keys().filter(|path| path.as_path() != root) {
            for role in [JdkRole::Module, JdkRole::Compiler] {
                if let Some(message) = check(role, Some(directory)) {
                    model.sdk_issues.push((
                        Some(directory.clone()),
                        message,
                        Section::Modules,
                        role,
                    ));
                }
            }
        }
    }

    fn module_view(
        &self,
        state: &Structure,
        root: &Path,
        path: &Path,
        module: &Module,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let mut view = v_flex()
            .gap_2()
            .w_full()
            .flex_none()
            .child(
                h_flex()
                    .w_full()
                    .gap_2()
                    .child(
                        Label::new(module.name(path))
                            .size(LabelSize::Large)
                            .weight(FontWeight::SEMIBOLD)
                            .truncate_middle()
                            .flex_1(),
                    )
                    .child(detail(module.system(), Color::Muted))
                    .child(self.manifests(module, cx)),
            )
            .child(path_row(0, ui::t("Module directory"), path, root))
            .child(
                h_flex()
                    .gap_1()
                    .pb_2()
                    .flex_wrap()
                    .border_b_1()
                    .border_color(cx.theme().colors().border_variant)
                    .children(
                        [
                            (Tab::Sources, ui::t("Sources")),
                            (Tab::Paths, ui::t("Paths")),
                            (Tab::Dependencies, ui::t("Dependencies")),
                            (Tab::Sdk, "SDK"),
                        ]
                        .into_iter()
                        .enumerate()
                        .map(|(index, (tab, label))| {
                            Button::new(("structure-tab", index), label)
                                .tab_index(0isize)
                                .toggle_state(tab == state.tab)
                                .size(ButtonSize::Medium)
                                .selected_style(ButtonStyle::Filled)
                                .selected_label_color(Color::Default)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if let Some(state) = &mut this.structure {
                                        state.tab = tab;
                                        state.page = 0;
                                    }
                                    this.scroll.set_offset(Default::default());
                                    cx.notify();
                                }))
                        }),
                    ),
            );
        let scope = scope_for(root, path);
        let maven_file = module
            .files
            .iter()
            .find(|file| file.path.file_name() == Some("pom.xml"));
        if matches!(state.tab, Tab::Sources | Tab::Paths) && maven_file.is_some() {
            let module = path.to_owned();
            view = view.child(
                h_flex().child(
                    Button::new("structure-select-folder", ui::t("Choose module directory…"))
                        .start_icon(Icon::new(IconName::FolderOpen).size(IconSize::Small))
                        .tab_index(0isize)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.choose_directory(module.clone(), cx)
                        })),
                ),
            );
        }
        if matches!(state.tab, Tab::Sources | Tab::Paths)
            && let Some(pom) = maven_file.cloned()
            && let Some(directory) = state
                .selected
                .as_deref()
                .filter(|selected| *selected != path && selected.starts_with(path))
            && let Some(folder) = self.project.read(cx).find_project_path(directory, cx)
            && folder.worktree_id == pom.worktree_id
            && self
                .project
                .read(cx)
                .worktree_for_id(folder.worktree_id, cx)
                .is_some_and(|tree| {
                    tree.read(cx)
                        .entry_for_path(&folder.path)
                        .is_some_and(|entry| {
                            entry.is_dir()
                                && !entry.is_ignored
                                && !entry.is_external
                                && !entry.is_private
                        })
                })
        {
            let options = if state.tab == Tab::Sources {
                vec![
                    (ui::t("Source directory"), DirectoryRole::Sources),
                    (ui::t("Test source directory"), DirectoryRole::Tests),
                    (ui::t("Resources"), DirectoryRole::Resources),
                    (ui::t("Test resources"), DirectoryRole::TestResources),
                ]
            } else {
                vec![
                    (ui::t("Output directory"), DirectoryRole::Output),
                    (ui::t("Test output directory"), DirectoryRole::TestOutput),
                ]
            };
            let picker = menu(
                options
                    .into_iter()
                    .map(|(label, role)| (label.to_owned(), false, role)),
                window,
                cx,
                move |this, role, window, cx| {
                    this.preview_directory(pom.clone(), folder.clone(), role, window, cx);
                },
            );
            view = view.child(
                h_flex()
                    .gap_2()
                    .child(
                        Label::new(relative(path, directory))
                            .flex_1()
                            .truncate_middle(),
                    )
                    .child(
                        DropdownMenu::new(
                            "mark-maven-directory",
                            ui::t("Mark directory as…"),
                            picker,
                        )
                        .aria_label(ui::t("Mark directory as…"))
                        .tab_index(0)
                        .style(DropdownStyle::Outlined),
                    ),
            );
        }
        match state.tab {
            Tab::Sources => {
                view = view.child(self.render_level(&scope, window, cx));
                let mut folders = module.folders();
                if module.jdt.is_none()
                    && module.maven.is_none()
                    && module.gradle.is_none()
                    && let Some(id) = state.tree
                    && let Some(tree) = self.project.read(cx).worktree_for_id(id, cx)
                {
                    use project::java_project::JavaRootKind;
                    let tree = tree.read(cx);
                    for (suffix, kind, test) in [
                        ("src/main/java", JavaRootKind::Source, false),
                        ("src/test/java", JavaRootKind::Source, true),
                        ("src/main/resources", JavaRootKind::Resource, false),
                        ("src/test/resources", JavaRootKind::Resource, true),
                    ] {
                        let directory = path.join(suffix);
                        if let Ok(relative) = directory.strip_prefix(root)
                            && let Ok(relative) = RelPath::new(relative, tree.path_style())
                            && tree.entry_for_path(&relative).is_some_and(|entry| {
                                entry.is_dir()
                                    && !entry.is_ignored
                                    && !entry.is_private
                                    && !entry.is_external
                            })
                        {
                            folders.insert(
                                directory,
                                model::folder(kind, test, ui::t("Inferred from path")),
                            );
                        }
                    }
                }
                if folders.is_empty() {
                    view = view.child(
                        if module.jdt.is_none() && module.maven.is_none() && module.gradle.is_none()
                        {
                            import_hint()
                        } else {
                            detail(ui::t("No source directories"), Color::Muted)
                        },
                    );
                }
                for (index, (directory, folder)) in folders.into_iter().enumerate() {
                    let full = directory.display().to_string();
                    let active = state
                        .selected
                        .as_ref()
                        .is_some_and(|selected| selected.starts_with(&directory));
                    view = view.child(
                        v_flex()
                            .flex_none()
                            .gap_1()
                            .px_2()
                            .py_1()
                            .rounded_sm()
                            .when(active, |view| view.bg(cx.theme().colors().element_selected))
                            .child(
                                h_flex()
                                    .gap_2()
                                    .child(
                                        Icon::new(IconName::Folder)
                                            .color(folder.color)
                                            .size(IconSize::Small),
                                    )
                                    .child(Label::new(folder.label).weight(FontWeight::MEDIUM))
                                    .child(div().flex_1())
                                    .child(detail(folder.origin, Color::Muted)),
                            )
                            .child(
                                h_flex()
                                    .pl_5()
                                    .child(
                                        Label::new(relative(path, &directory))
                                            .truncate_middle()
                                            .flex_1(),
                                    )
                                    .child(
                                        IconButton::new(("copy-source", index), IconName::Copy)
                                            .tab_index(0isize)
                                            .aria_label(ui::t("Copy path"))
                                            .tooltip(Tooltip::text(full.clone()))
                                            .on_click(move |_, _, cx| {
                                                cx.write_to_clipboard(ClipboardItem::new_string(
                                                    full.clone(),
                                                ))
                                            }),
                                    ),
                            ),
                    );
                }
            }
            Tab::Paths => {
                let mut paths = BTreeSet::new();
                if let Some(maven) = module.maven {
                    for (label, output) in [
                        (ui::t("Output directory"), &maven.output_directory),
                        (ui::t("Test output directory"), &maven.test_output_directory),
                    ] {
                        if let Some(output) = output {
                            paths.insert((format!("Maven · {label}"), output));
                        }
                    }
                }
                if let Some(gradle) = module.gradle {
                    for set in &gradle.source_sets {
                        for output in &set.classes {
                            paths.insert((format!("Gradle · {}", set.name), output));
                        }
                    }
                }
                if let Some(jdt) = module.jdt {
                    if let Some(output) = &jdt.output {
                        paths.insert(("JDT LS".to_owned(), output));
                    }
                    for source in &jdt.roots {
                        if let Some(output) = &source.output {
                            paths.insert((relative(path, &source.path), output));
                        }
                    }
                }
                if paths.is_empty() {
                    view = view.child(detail(ui::t("No imported output paths"), Color::Muted));
                }
                for (index, (name, output)) in paths.into_iter().enumerate() {
                    view = view.child(path_row(index + 1, name, output, path));
                }
            }
            Tab::Dependencies => {
                let mut entries = BTreeSet::new();
                if let Some(maven) = module.maven {
                    for dependency in &maven.dependencies {
                        entries.insert((
                            format!("Maven · {}", dependency.scope),
                            dependency.coordinate.clone(),
                        ));
                    }
                }
                if let Some(gradle) = module.gradle {
                    for dependency in &gradle.dependencies {
                        entries.insert((
                            dependency.configuration.clone(),
                            dependency
                                .selected
                                .as_ref()
                                .unwrap_or(&dependency.requested)
                                .clone(),
                        ));
                    }
                }
                if let Some(jdt) = module.jdt {
                    for dependency in &jdt.dependencies {
                        entries.insert((
                            format!(
                                "{} · {}",
                                ui::t("Module"),
                                dependency.scope.as_deref().unwrap_or("JDT LS")
                            ),
                            dependency.project.clone(),
                        ));
                    }
                    for library in &jdt.libraries {
                        entries.insert((
                            library.scope.clone().unwrap_or_else(|| "JDT LS".to_owned()),
                            library.binary.display().to_string(),
                        ));
                    }
                }
                if entries.is_empty() {
                    view = view.child(
                        if module.jdt.is_none() && module.maven.is_none() && module.gradle.is_none()
                        {
                            import_hint()
                        } else {
                            detail(ui::t("No dependencies"), Color::Muted)
                        },
                    );
                }
                let page = state.page.min(entries.len().saturating_sub(1) / PAGE_SIZE);
                view = view.child(self.pagination(page, entries.len(), cx));
                for (index, (scope, name)) in entries
                    .into_iter()
                    .skip(page * PAGE_SIZE)
                    .take(PAGE_SIZE)
                    .enumerate()
                {
                    view = view.child(
                        row(scope, name.clone())
                            .id(("dependency", index))
                            .tooltip(Tooltip::text(name)),
                    );
                }
            }
            Tab::Sdk => {
                let role = if scope.module.is_none() {
                    JdkRole::Project
                } else {
                    JdkRole::Module
                };
                view = view
                    .child(self.render_binding(Some((&scope, role)), window, cx))
                    .child(self.render_level(&scope, window, cx))
                    .child(self.render_binding(Some((&scope, JdkRole::Compiler)), window, cx));
                if let Some(jdt) = module.jdt {
                    view =
                        view.child(self.render_model(&scope, std::slice::from_ref(&jdt.compiler)));
                }
                if let Some(gradle) = module.gradle {
                    for set in &gradle.source_sets {
                        if let Some(version) = set.release {
                            view = view.child(row(
                                format!("{} · --release", set.name),
                                version.to_string(),
                            ));
                        }
                        if let Some(home) = &set.compiler_home {
                            view = view.child(row(
                                format!("{} · javac", set.name),
                                home.display().to_string(),
                            ));
                        }
                    }
                }
            }
        }
        view
    }

    fn pagination(&self, page: usize, total: usize, cx: &mut Context<Self>) -> Div {
        let pages = total.div_ceil(PAGE_SIZE);
        h_flex().gap_1().when(pages > 1, |row| {
            row.child(detail(
                format!("{} / {pages} · {total}", page + 1),
                Color::Muted,
            ))
            .children(
                [
                    (ui::t("Previous"), page.saturating_sub(1), page == 0),
                    (ui::t("Next"), page + 1, page + 1 >= pages),
                ]
                .into_iter()
                .enumerate()
                .map(|(index, (label, next, disabled))| {
                    Button::new(("structure-page", index), label)
                        .tab_index(0isize)
                        .disabled(disabled)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if let Some(state) = &mut this.structure {
                                state.page = next;
                            }
                            this.scroll.set_offset(Default::default());
                            cx.notify();
                        }))
                }),
            )
        })
    }

    fn library_view(
        &self,
        model: &Model,
        root: &Path,
        query: &str,
        page: usize,
        cx: &mut Context<Self>,
    ) -> Div {
        let mut entries =
            std::collections::BTreeMap::<&Path, (Option<&Path>, BTreeSet<String>)>::new();
        for (path, module) in &model.modules {
            if let Some(jdt) = module.jdt {
                for library in &jdt.libraries {
                    let entry = entries.entry(&library.binary).or_default();
                    entry.0 = entry.0.or(library.sources.as_deref());
                    entry.1.insert(module.name(path));
                }
            }
        }
        entries.retain(|path, (_, names)| {
            path.to_string_lossy().to_lowercase().contains(query)
                || names.iter().any(|name| name.to_lowercase().contains(query))
        });
        if entries.is_empty() {
            return v_flex().child(detail(
                ui::t("No matching libraries in the Java classpath."),
                Color::Muted,
            ));
        }
        let page = page.min(entries.len().saturating_sub(1) / PAGE_SIZE);
        v_flex()
            .gap_2()
            .child(self.pagination(page, entries.len(), cx))
            .children(
                entries
                    .into_iter()
                    .skip(page * PAGE_SIZE)
                    .take(PAGE_SIZE)
                    .enumerate()
                    .map(|(index, (path, (sources, names)))| {
                        v_flex()
                            .gap_1()
                            .flex_none()
                            .py_2()
                            .border_b_1()
                            .border_color(cx.theme().colors().border_variant)
                            .child(
                                Label::new(
                                    path.file_name()
                                        .unwrap_or_default()
                                        .to_string_lossy()
                                        .into_owned(),
                                )
                                .weight(FontWeight::SEMIBOLD)
                                .truncate_middle(),
                            )
                            .child(detail(
                                names.into_iter().collect::<Vec<_>>().join(", "),
                                Color::Muted,
                            ))
                            .child(path_row(index * 2, ui::t("Library"), path, root))
                            .when_some(sources, |view, source| {
                                view.child(path_row(index * 2 + 1, ui::t("Sources"), source, root))
                            })
                    }),
            )
    }
    pub(super) fn render_structure(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(state) = &self.structure else {
            return div().into_any_element();
        };
        let font = theme_settings::setup_ui_font(window, cx);
        let dirty = self.settings_modified();
        let project = self.project.read(cx);
        let choices: Vec<_> = project
            .visible_worktrees(cx)
            .filter(|tree| !tree.read(cx).is_single_file())
            .map(|tree| {
                let tree = tree.read(cx);
                (
                    tree.abs_path().display().to_string(),
                    Some(tree.id()) == state.tree,
                    tree.id(),
                )
            })
            .collect();
        let root = self.root.as_deref().unwrap_or(Path::new(""));
        let current = state
            .tree
            .filter(|id| choices.iter().any(|(_, _, other)| id == other))
            .filter(|id| {
                project
                    .worktree_for_id(*id, cx)
                    .is_some_and(|tree| tree.read(cx).abs_path().as_ref() == root)
            });
        let restricted = TrustedWorktrees::try_get_global(cx).is_some_and(|trust| {
            trust
                .read(cx)
                .restricted_worktrees(&project.worktree_store(), cx)
                .iter()
                .any(|(id, _)| Some(*id) == current)
        });
        let local = project.is_local() && !project.is_shared();
        let available = local && !restricted && current.is_some();
        let reports = current
            .filter(|_| available)
            .map(|id| model::Reports::read(project, id, root, cx))
            .unwrap_or_default();
        let mut model = if available {
            Model::build(&reports, root, &state.index)
        } else {
            Model::default()
        };
        if available {
            self.add_sdk_issues(root, &mut model);
            self.add_service_issues(&mut model, cx);
        }
        let has_java = state.index.has_java
            || state.environment.repair.is_some()
            || !model.modules.is_empty()
            || self.settings.projects.as_ref().is_some_and(|projects| {
                root.to_str()
                    .is_some_and(|path| projects.contains_key(path))
            });
        let picker = menu(choices.clone(), window, cx, |this, id, window, cx| {
            this.locate(
                Some(ProjectPath {
                    worktree_id: id,
                    path: RelPath::empty().into(),
                }),
                false,
                None,
                window,
                cx,
            );
        });
        let title = h_flex()
            .flex_none()
            .w_full()
            .h(px(49.))
            .pr_3()
            .gap_3()
            .pl(if cfg!(target_os = "macos") {
                px(86.)
            } else {
                px(16.)
            })
            .border_b_1()
            .border_color(cx.theme().colors().border)
            .bg(cx.theme().colors().title_bar_background)
            .child(
                h_flex()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .id("structure-drag")
                    .when(cfg!(target_os = "macos"), |area| {
                        area.window_control_area(gpui::WindowControlArea::Drag)
                            .on_mouse_move(|event, window, _| {
                                if event.pressed_button == Some(gpui::MouseButton::Left) {
                                    window.start_window_move();
                                }
                            })
                            .on_click(|event, window, _| {
                                if event.click_count() == 2 {
                                    window.titlebar_double_click();
                                }
                            })
                    })
                    .child(Label::new(ui::t("Project Structure")).weight(FontWeight::SEMIBOLD)),
            )
            .when(!choices.is_empty(), |title| {
                title.child(
                    div()
                        .min_w_0()
                        .w((window.viewport_size().width * 0.48).min(px(510.)))
                        .child(
                            dropdown(
                                "structure-root",
                                ui::t("Project"),
                                current
                                    .map(|_| root.display().to_string())
                                    .unwrap_or_else(|| ui::t("Choose a project folder").into()),
                                picker,
                            )
                            .disabled(self.busy()),
                        ),
                )
            })
            .child(
                IconButton::new("refresh-structure", IconName::RotateCw)
                    .tab_index(0isize)
                    .aria_label(ui::t("Refresh"))
                    .tooltip(Tooltip::text(ui::t("Refresh")))
                    .disabled(!available || state.indexing.is_some())
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if let Some(id) = current {
                            this.index(cx);
                            this.project
                                .update(cx, |project, cx| project.refresh_java_project(id, cx));
                            this.refresh(cx);
                        }
                    })),
            );
        let compact = window.viewport_size().width < px(850.);
        let mut sidebar = v_flex()
            .id("structure-nav")
            .w(px(178.))
            .flex_none()
            .h_full()
            .p_2()
            .gap_1()
            .overflow_y_scroll()
            .border_r_1()
            .border_color(cx.theme().colors().border_variant)
            .bg(cx.theme().colors().panel_background);
        for (index, (section, icon, key)) in SECTIONS.into_iter().enumerate() {
            if !has_java
                && available
                && state.indexing.is_none()
                && matches!(
                    section,
                    Section::Modules | Section::Libraries | Section::Tools | Section::Problems
                )
            {
                continue;
            }
            if let Some(group) = match section {
                Section::Project => Some(ui::t("Project Settings")),
                Section::Installed => Some(ui::t("Platform Settings")),
                _ => None,
            } {
                sidebar = sidebar.child(
                    div()
                        .pt_2()
                        .pb_1()
                        .px_2()
                        .child(detail(group, Color::Muted).weight(FontWeight::SEMIBOLD)),
                );
            }
            if section == Section::Problems {
                sidebar = sidebar.child(div().my_2().h_px().bg(cx.theme().colors().border));
            }
            let mut label = ui::t(key).to_string();
            let count = model.issues.len() + model.sdk_issues.len() + model.maven_issues.len();
            if section == Section::Problems && count > 0 {
                label.push_str(&format!("  {count}"));
            }
            sidebar = sidebar.child(
                navigation(
                    ("structure-section", index),
                    label,
                    icon,
                    section == state.section,
                )
                .on_click(cx.listener(move |this, _, window, cx| {
                    if let Some(state) = &mut this.structure {
                        state.section = section;
                        state.environment.repair = None;
                        state.search.update(cx, |input, cx| input.clear(window, cx));
                    }
                    this.reset_scroll();
                    this.refresh_build_tools(cx);
                    cx.notify();
                })),
            );
        }
        let mut body = v_flex().size_full().min_w_0().flex_1();
        let mut content = v_flex().w_full().flex_none().gap_2().p_4();
        let mut middle = None;
        let scope = Scope {
            root: root.to_owned(),
            module: None,
            run: None,
        };
        let selected = model.selected(state.selected.as_deref());
        let query = state.search.read(cx).text(cx).trim().to_lowercase();
        let title_label = SECTIONS
            .iter()
            .find(|(section, _, _)| state.section == *section)
            .map(|(_, _, key)| ui::t(key))
            .unwrap_or_default();
        if !matches!(state.section, Section::Modules | Section::Installed) {
            content = content.child(
                Label::new(title_label)
                    .size(LabelSize::Large)
                    .weight(FontWeight::SEMIBOLD),
            );
        }
        if available && (model.loading || state.indexing.is_some()) {
            content = content.child(LoadingLabel::new(ui::t("Loading project structure")));
        }
        content = match state.section {
            Section::Installed => content.child(self.render_installed(window, cx)),
            Section::Download => content.child(self.render_download(window, cx)),
            _ if current.is_none() => content.child(Label::new(if choices.is_empty() {
                ui::t("This project has no folders open.")
            } else {
                ui::t("Choose a project folder")
            })),
            _ if restricted && local => content
                .child(
                    h_flex().gap_2()
                        .child(Icon::new(IconName::Lock).size(IconSize::Small).color(Color::Warning))
                        .child(Label::new(ui::t("Restricted Mode")).weight(FontWeight::SEMIBOLD)),
                )
                .child(detail(
                    ui::t("Review project trust before loading the Java model or running build tools."),
                    Color::Muted,
                ))
                .child(h_flex().child(
                    Button::new("structure-trust", ui::t("Manage Trust"))
                        .style(ButtonStyle::Outlined)
                        .end_icon(Icon::new(IconName::ArrowUpRight).size(IconSize::Small))
                        .tab_index(0isize)
                        .on_click(cx.listener(|this, _, _, cx| this.review_trust(cx))),
                )),
            _ if !available => content.child(Label::new(
                ui::t("Project structure requires a local, unshared project.")
            )),
            Section::Project => {
                let systems = model
                    .modules
                    .values()
                    .map(Module::system)
                    .collect::<BTreeSet<_>>();
                let mut overview = content
                    .child(row(
                        ui::t("Project name"),
                        root.file_name()
                            .unwrap_or_default()
                            .to_string_lossy()
                            .into_owned(),
                    ))
                    .child(path_row(0, ui::t("Project root"), root, Path::new("")))
                    .when(!systems.is_empty(), |view| {
                        view.child(row(
                            ui::t("Build system"),
                            systems.into_iter().collect::<Vec<_>>().join(" · "),
                        ))
                    })
                    .when(has_java, |overview| {
                        overview.child(row(ui::t("Modules"), model.modules.len().to_string()))
                    });
                if let Some(id) = current {
                    let handle = state.original.downcast::<workspace::MultiWorkspace>();
                    overview = overview.child(
                        h_flex()
                            .gap_2()
                            .when_some(model.modules.get(root), |row, module| {
                                row.child(self.manifests(module, cx))
                            })
                            .child(
                                Button::new("structure-settings", ui::t("Project Settings…"))
                                    .start_icon(Icon::new(IconName::Settings).size(IconSize::Small))
                                    .tab_index(0isize)
                                    .on_click(move |_, _, cx| {
                                        crate::open_settings_editor(None, Some(id), handle, cx)
                                    }),
                            ),
                    );
                }
                if has_java {
                    overview = overview
                        .child(heading(ui::t("Java toolchain"), cx))
                        .child(self.render_binding(Some((&scope, JdkRole::Project)), window, cx))
                        .child(self.render_level(&scope, window, cx))
                        .child(self.render_binding(Some((&scope, JdkRole::Compiler)), window, cx))
                        .child(self.import_status(window, cx));
                    if let Some(path) = selected.filter(|path| {
                        state
                            .selected
                            .as_ref()
                            .is_some_and(|selection| selection.starts_with(path))
                    }) && let Some(module) = model.modules.get(path)
                    {
                        let path = path.to_owned();
                        overview = overview.child(heading(ui::t("Current module"), cx)).child(
                            Button::new("structure-active", module.name(&path))
                                .tab_index(0isize)
                                .end_icon(Icon::new(IconName::ArrowUpRight).size(IconSize::Small))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.show_module(path.clone(), Tab::Sources, cx)
                                })),
                        );
                        if let Some(imported) = module.jdt {
                            overview = overview.child(self.render_model(
                                &scope_for(root, &imported.directory),
                                std::slice::from_ref(&imported.compiler),
                            ));
                        }
                    }
                    for launcher in &model.launchers {
                        overview = overview.child(detail(launcher.clone(), Color::Muted));
                    }
                    if !model.imported && !model.loading {
                        overview = overview.child(import_hint());
                    }
                }
                overview
            }
            Section::Tools => {
                let tools = self.render_environment(content, &scope, window, cx);
                let tasks = self
                    .settings
                    .projects
                    .as_ref()
                    .and_then(|projects| projects.get(root.to_str()?))
                    .and_then(|project| project.runs.as_ref())
                    .map(|runs| runs.keys().cloned().collect())
                    .unwrap_or_default();
                let task = self.run.read(cx).text(cx);
                tools
                    .child(heading(ui::t("Run configuration"), cx))
                    .child(self.render_scope_input(false, tasks, window, cx))
                    .when(!task.trim().is_empty(), |view| {
                        view.child(self.render_binding(
                            Some((
                                &Scope {
                                    run: Some(task.trim().to_owned()),
                                    ..scope
                                },
                                JdkRole::Run,
                            )),
                            window,
                            cx,
                        ))
                    })
            }
            Section::Modules => {
                let matches: Vec<_> = model
                    .modules
                    .iter()
                    .filter(|(path, module)| {
                        module.name(path).to_lowercase().contains(&query)
                            || relative(root, path).to_lowercase().contains(&query)
                    })
                    .collect();
                let visible = selected
                    .filter(|path| {
                        matches
                            .iter()
                            .any(|(candidate, _)| candidate.as_path() == *path)
                    })
                    .or_else(|| matches.first().map(|(path, _)| path.as_path()));
                let mut list = v_flex()
                    .id("structure-modules")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .track_scroll(&state.modules_scroll)
                    .gap_1();
                for (index, (path, module)) in matches.iter().enumerate() {
                    let path = path.to_path_buf();
                    list = list.child(
                        navigation(
                            ("structure-module", index),
                            module.name(&path),
                            IconName::Folder,
                            visible == Some(path.as_path()),
                        )
                        .tooltip(Tooltip::text(path.display().to_string()))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if let Some(state) = &mut this.structure {
                                state.selected = Some(path.clone());
                                state.page = 0;
                            }
                            this.scroll.set_offset(Default::default());
                            cx.notify();
                        })),
                    );
                }
                if compact {
                    let options = matches.iter().map(|(path, module)| {
                        (
                            module.name(path),
                            Some(path.as_path()) == visible,
                            path.to_path_buf(),
                        )
                    });
                    let picker = menu(options, window, cx, |this, path, _, cx| {
                        if let Some(state) = &mut this.structure {
                            state.selected = Some(path);
                            state.page = 0;
                        }
                        this.scroll.set_offset(Default::default());
                        cx.notify();
                    });
                    content = content.child(state.search.clone()).child(dropdown(
                        "choose-module",
                        ui::t("Module"),
                        visible.map(|path| relative(root, path)).unwrap_or_default(),
                        picker,
                    ));
                } else {
                    middle = Some(
                        v_flex()
                            .w(px(224.))
                            .h_full()
                            .flex_none()
                            .p_2()
                            .gap_2()
                            .border_r_1()
                            .border_color(cx.theme().colors().border_variant)
                            .child(state.search.clone())
                            .child(list),
                    );
                }
                if let Some(path) = visible
                    && let Some(module) = model.modules.get(path)
                {
                    content.child(self.module_view(state, root, path, module, window, cx))
                } else if !query.is_empty() {
                    content.child(Label::new(ui::t("No matching modules")))
                } else {
                    content.child(import_hint())
                }
            }
            Section::Libraries => content
                .child(state.search.clone())
                .child(self.library_view(&model, root, &query, state.page, cx)),
            Section::Problems => {
                if model.issues.is_empty()
                    && model.sdk_issues.is_empty()
                    && model.maven_issues.is_empty()
                {
                    content = content.child(if !model.imported {
                        import_hint()
                    } else {
                        detail(
                            ui::t("No project structure problems found."),
                            Color::Success,
                        )
                    });
                }
                for (index, (path, message, section, role)) in
                    model.sdk_issues.iter().cloned().enumerate()
                {
                    let label = path
                        .as_deref()
                        .map(|path| relative(root, path))
                        .unwrap_or_else(|| {
                            if section == Section::Project {
                                ui::t("Project")
                            } else {
                                ui::t("Build tools")
                            }
                            .to_owned()
                        });
                    content = content.child(
                        v_flex()
                            .gap_1()
                            .pb_2()
                            .child(Label::new(message).color(Color::Warning))
                            .child(
                                Button::new(("structure-sdk-issue", index), label)
                                    .tab_index(0isize)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        if let Some(path) = path.clone() {
                                            this.show_module(path, Tab::Sdk, cx);
                                        } else if let Some(state) = &mut this.structure {
                                            state.section = section;
                                            state.environment.repair =
                                                (section == Section::Tools).then_some(role);
                                            this.reset_scroll();
                                            this.refresh_build_tools(cx);
                                            cx.notify();
                                        }
                                    })),
                            ),
                    );
                }
                for (index, (directory, message)) in model.maven_issues.iter().enumerate() {
                    let directory = directory.clone();
                    let label = format!("Maven · {}", relative(root, &directory));
                    content = content.child(
                        v_flex()
                            .gap_1()
                            .pb_2()
                            .child(Label::new(*message).color(Color::Warning))
                            .child(
                                Button::new(("structure-maven-issue", index), label)
                                    .tab_index(0isize)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.select_build_tool(directory.clone(), false, cx);
                                    })),
                            ),
                    );
                }
                for (index, (path, message)) in model.issues.iter().enumerate() {
                    content = content.child(
                        v_flex()
                            .gap_1()
                            .pb_2()
                            .child(Label::new(message.clone()).color(Color::Warning))
                            .when_some(path.clone(), |view, path| {
                                view.child(
                                    Button::new(("structure-issue", index), relative(root, &path))
                                        .tab_index(0isize)
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.show_module(path.clone(), Tab::Dependencies, cx)
                                        })),
                                )
                            }),
                    );
                }
                content
            }
        };
        body = body.child(
            div()
                .relative()
                .flex_1()
                .min_h_0()
                .w_full()
                .vertical_scrollbar_for(&self.scroll, window, cx)
                .child(
                    div()
                        .id("structure-content")
                        .absolute()
                        .inset_0()
                        .size_full()
                        .overflow_y_scroll()
                        .track_scroll(&self.scroll)
                        .child(content),
                ),
        );
        let footer = h_flex()
            .flex_none()
            .min_h(px(48.))
            .w_full()
            .gap_2()
            .px_3()
            .py_2()
            .border_t_1()
            .border_color(cx.theme().colors().border_variant)
            .child(div().min_w_0().flex_1().child(
                if let Some(operation) = &state.environment.busy {
                    detail(operation.label(), Color::Muted)
                } else if self.saving {
                    detail(ui::t("Saving…"), Color::Muted)
                } else if let Some((text, color)) = &self.status {
                    detail(text.clone(), *color)
                } else {
                    detail(
                        ui::t("JDK settings are stored on this computer."),
                        Color::Muted,
                    )
                },
            ))
            .when(dirty, |footer| {
                footer.child(
                    Button::new("discard-structure", ui::t("Discard Changes"))
                        .tab_index(0isize)
                        .disabled(self.saving)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.settings = jdk_settings(cx);
                            if let Some(state) = &mut this.structure {
                                state.saved = this.settings.clone();
                                state.environment.edits.clear();
                            }
                            this.status = None;
                            this.refresh(cx);
                        })),
                )
            })
            .child(
                Button::new("apply-structure", ui::t("Apply"))
                    .tab_index(0isize)
                    .style(ButtonStyle::Filled)
                    .disabled(
                        !dirty
                            || self.busy()
                            || (!available
                                && (self.settings.projects != state.saved.projects
                                    || !state.environment.edits.is_empty())),
                    )
                    .on_click(cx.listener(|this, _, _, cx| this.apply(cx))),
            )
            .child(
                Button::new("close-structure", ui::t("Close"))
                    .tab_index(0isize)
                    .style(ButtonStyle::Outlined)
                    .on_click(cx.listener(|this, _, window, cx| {
                        if this.can_close(window, cx) {
                            window.remove_window()
                        }
                    })),
            );
        workspace::client_side_decorations(
            v_flex()
                .id("project-structure")
                .key_context("ProjectStructure")
                .size_full()
                .font(font)
                .bg(cx.theme().colors().background)
                .text_color(cx.theme().colors().text)
                .track_focus(&self.focus)
                .tab_group()
                .on_action(cx.listener(|this, _: &menu::Cancel, window, cx| {
                    if this.can_close(window, cx) {
                        window.remove_window()
                    }
                }))
                .on_action(cx.listener(|this, _: &workspace::CloseWindow, window, cx| {
                    if this.can_close(window, cx) {
                        window.remove_window()
                    }
                }))
                .on_key_down(cx.listener(|_, event: &KeyDownEvent, window, cx| {
                    if event.keystroke.key == "tab"
                        && !event.keystroke.modifiers.platform
                        && !event.keystroke.modifiers.control
                        && !event.keystroke.modifiers.alt
                    {
                        if event.keystroke.modifiers.shift {
                            window.focus_prev(cx)
                        } else {
                            window.focus_next(cx)
                        }
                        cx.stop_propagation();
                    }
                }))
                .children(state.title_bar.clone())
                .child(title)
                .child(
                    h_flex()
                        .min_h_0()
                        .flex_1()
                        .w_full()
                        .child(sidebar)
                        .children(middle)
                        .child(body),
                )
                .child(footer),
            window,
            cx,
        )
        .into_any_element()
    }

    fn show_module(&mut self, path: PathBuf, tab: Tab, cx: &mut Context<Self>) {
        if let Some(state) = &mut self.structure {
            state.section = Section::Modules;
            state.selected = Some(path);
            state.tab = tab;
        }
        self.refresh_build_tools(cx);
        self.reset_scroll();
        cx.notify();
    }

    fn choose_directory(&mut self, module: PathBuf, cx: &mut Context<Self>) {
        let choice = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some(ui::t("Choose module directory…").into()),
        });
        cx.spawn(async move |this, cx| {
            let selection = choice.await;
            this.update(cx, |this, cx| match selection {
                Ok(Ok(Some(paths))) => {
                    let Some(path) = paths.into_iter().next() else {
                        return;
                    };
                    if let Some(state) = &mut this.structure
                        && path.starts_with(&module)
                        && path != module
                        && this
                            .project
                            .read(cx)
                            .find_project_path(&path, cx)
                            .is_some_and(|folder| Some(folder.worktree_id) == state.tree)
                    {
                        state.selected = Some(path);
                        this.status = None;
                    } else {
                        this.status = Some((
                            ui::t("Choose a folder inside the selected module.").into(),
                            Color::Warning,
                        ));
                    }
                    cx.notify();
                }
                Ok(Ok(None)) => {}
                Ok(Err(error)) => this.error(ui::t("Cannot edit this directory."), error, cx),
                Err(error) => this.error(ui::t("Cannot edit this directory."), error.into(), cx),
            })
            .log_err();
        })
        .detach();
    }

    fn manifests(&self, module: &Module, cx: &mut Context<Self>) -> Div {
        h_flex()
            .gap_1()
            .flex_wrap()
            .children(
                module
                    .files
                    .iter()
                    .cloned()
                    .enumerate()
                    .map(|(index, file)| {
                        Button::new(
                            ("structure-file", index),
                            file.path.file_name().unwrap_or_default().to_owned(),
                        )
                        .tab_index(0isize)
                        .style(ButtonStyle::Outlined)
                        .end_icon(Icon::new(IconName::ArrowUpRight).size(IconSize::Small))
                        .tooltip(Tooltip::text(file.path.as_std_path().display().to_string()))
                        .on_click(
                            cx.listener(move |this, _, _, cx| this.open_manifest(file.clone(), cx)),
                        )
                    }),
            )
    }
    fn locate(
        &mut self,
        target: Option<ProjectPath>,
        context: bool,
        role: Option<DirectoryRole>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.busy() {
            return;
        }
        let Some(state) = &mut self.structure else {
            return;
        };
        let mut trees = self
            .project
            .read(cx)
            .visible_worktrees(cx)
            .filter(|tree| !tree.read(cx).is_single_file());
        let tree = match &target {
            Some(target) => trees.find(|tree| tree.read(cx).id() == target.worktree_id),
            None => trees.next().filter(|_| trees.next().is_none()),
        };
        drop(trees);
        let id = tree.as_ref().map(|tree| tree.read(cx).id());
        if state.tree != id
            && (state.saved != self.settings || !state.environment.edits.is_empty() || self.saving)
        {
            self.status = Some((
                ui::t("Apply or discard changes before switching projects.").into(),
                Color::Warning,
            ));
            cx.notify();
            return;
        }
        state.tree = id;
        state.environment.repair = None;
        self.root = tree.map(|tree| tree.read(cx).abs_path().to_path_buf());
        state.selected = self
            .root
            .as_ref()
            .zip(target.as_ref())
            .map(|(root, path)| root.join(path.path.as_std_path()));
        state.section = if context && target.as_ref().is_some_and(|path| !path.path.is_empty()) {
            Section::Modules
        } else {
            Section::Project
        };
        state.tab = Tab::Sources;
        state.index = Index::default();
        state.search.update(cx, |input, cx| input.clear(window, cx));
        self.run.update(cx, |input, cx| input.clear(window, cx));
        self.status = None;
        self.reset_scroll();
        self.index(cx);
        self.refresh(cx);
        if let (Some(role), Some(folder)) = (role, target)
            && Some(folder.worktree_id) == id
            && let Some(tree) = self
                .project
                .read(cx)
                .worktree_for_id(folder.worktree_id, cx)
            && let Some(pom) = directory_edit::module_pom(tree.read(cx), &folder.path)
        {
            self.preview_directory(pom, folder, role, window, cx);
        }
        cx.notify();
    }

    fn index(&mut self, cx: &mut Context<Self>) {
        let Some(state) = &mut self.structure else {
            return;
        };
        state.indexing = None;
        let Some(id) = state.tree else { return };
        let project = self.project.read(cx);
        let Some(tree) = project.worktree_for_id(id, cx) else {
            return;
        };
        if !project.is_local() || project.is_shared() {
            return;
        }
        let snapshot = tree.read(cx).snapshot();
        state.indexing = Some(cx.spawn(async move |this, cx| {
            let index = cx
                .background_spawn(async move {
                    let mut index = Index::default();
                    for entry in snapshot.files(false, 0) {
                        if entry.is_external || entry.is_ignored || entry.is_private {
                            continue;
                        }
                        index.has_java |= entry.path.extension() == Some("java");
                        if model::manifest(entry.path.file_name())
                            && let Some(parent) = entry.path.parent()
                        {
                            index
                                .manifests
                                .entry(snapshot.abs_path().join(parent.as_std_path()))
                                .or_default()
                                .push(ProjectPath {
                                    worktree_id: id,
                                    path: entry.path.clone(),
                                });
                        }
                    }
                    index
                })
                .await;
            this.update(cx, |this, cx| {
                if let Some(state) = &mut this.structure {
                    state.index = index;
                    state.indexing = None;
                    this.refresh_build_tools(cx);
                    cx.notify();
                }
            })
            .log_err();
        }));
        self.refresh_build_tools(cx);
    }

    fn reset_scroll(&mut self) {
        self.scroll.set_offset(Default::default());
        if let Some(state) = &mut self.structure {
            state.page = 0;
            state.modules_scroll.set_offset(Default::default());
        }
    }

    fn review_trust(&mut self, cx: &mut Context<Self>) {
        let Some(state) = &self.structure else { return };
        let (Some(owner), Some(tree), Some(root)) =
            (state.owner.upgrade(), state.tree, self.root.as_deref())
        else {
            return;
        };
        let opened = state.original.update(cx, |view, window, cx| {
            if let Ok(multi) = view.downcast::<workspace::MultiWorkspace>()
                && multi.read(cx).workspace() != &owner
            {
                return false;
            }
            let project = owner.read(cx).project();
            let Some(trust) = TrustedWorktrees::try_get_global(cx) else {
                return false;
            };
            if project != &self.project
                || !project.read(cx).is_local()
                || project.read(cx).is_shared()
                || !trust
                    .read(cx)
                    .restricted_worktrees(&project.read(cx).worktree_store(), cx)
                    .iter()
                    .any(|(id, path)| *id == tree && path.as_ref() == root)
            {
                return false;
            }
            let Some(target) = project.read(cx).worktree_for_id(tree, cx) else {
                return false;
            };
            if preview_size(cx).is_none() {
                window.activate_window();
            }
            owner.update(cx, |workspace, cx| {
                use workspace::security_modal::SecurityModal;
                if workspace.active_modal::<SecurityModal>(cx).is_none() {
                    if workspace.has_active_modal(window, cx) {
                        return false;
                    }
                    workspace.show_worktree_trust_security_modal(true, window, cx);
                }
                let Some(prompt) = workspace.active_modal::<SecurityModal>(cx) else {
                    return false;
                };
                prompt.update(cx, |prompt, cx| prompt.review_only(&target, cx));
                window.focus(&prompt.focus_handle(cx), cx);
                true
            })
        });
        if opened.log_err() != Some(true) {
            self.status = Some((
                ui::t("The selected project changed. Reopen Project Structure and try again.")
                    .into(),
                Color::Warning,
            ));
            cx.notify();
        }
    }

    fn can_close(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.transfer.is_some() || self.saving {
            if self.transfer.is_some() {
                if let Some(state) = &mut self.structure {
                    state.section = Section::Download;
                }
                self.status = Some((
                    ui::t("Cancel the download or wait for it to finish.").into(),
                    Color::Warning,
                ));
            }
            cx.notify();
            return false;
        }
        if self.structure.as_ref().is_some_and(|state| {
            state.saved != self.settings || !state.environment.edits.is_empty()
        }) {
            let answer = window.prompt(
                gpui::PromptLevel::Warning,
                ui::t("Discard project structure changes?"),
                None,
                &[
                    gpui::PromptButton::new(ui::t("Discard Changes")),
                    gpui::PromptButton::cancel(ui::t("Cancel")),
                ],
                cx,
            );
            cx.spawn_in(window, async move |_, cx| {
                if answer.await? == 0 {
                    cx.update(|window, _| window.remove_window())?;
                }
                anyhow::Ok(())
            })
            .detach_and_log_err(cx);
            return false;
        }
        true
    }

    pub(super) fn apply(&mut self, cx: &mut Context<Self>) {
        self.apply_settings(None, cx)
    }

    fn open_manifest(&mut self, path: ProjectPath, cx: &mut Context<Self>) {
        let Some(state) = &self.structure else { return };
        let Some(owner) = state.owner.upgrade() else {
            return;
        };
        let original = state.original;
        cx.spawn(async move |this, cx| {
            let result = async {
                original
                    .update(cx, |_, window, cx| {
                        if preview_size(cx).is_none() {
                            window.activate_window();
                        }
                        owner.update(cx, |workspace, cx| {
                            workspace.open_path(path, None, true, window, cx)
                        })
                    })?
                    .await?;
                anyhow::Ok(())
            }
            .await;
            if let Err(error) = result {
                this.update(cx, |this, cx| {
                    this.error(ui::t("Could not open build file."), error, cx)
                })
                .log_err();
            }
        })
        .detach();
    }

    fn preview_directory(
        &mut self,
        pom: ProjectPath,
        folder: ProjectPath,
        role: DirectoryRole,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(state) = &self.structure else { return };
        let original = state.original;
        let owner = state.owner.clone();
        let project = self.project.clone();
        let check =
            |project: &Entity<Project>, pom: &ProjectPath, folder: &ProjectPath, cx: &mut App| {
                project.update(cx, |project, cx| {
                    check_directory_target(project, pom, folder, cx)
                })
            };
        if let Err(error) = check(&project, &pom, &folder, cx) {
            self.error(ui::t("Cannot edit this directory."), error, cx);
            return;
        }
        let open = project.update(cx, |project, cx| project.open_buffer(pom.clone(), cx));
        cx.spawn_in(window, async move |this, cx| {
            let result = async {
                let buffer = open.await?;
                let (text, version) = buffer.read_with(cx, |buffer, _| {
                    ensure!(
                        !buffer.is_dirty() && !buffer.has_conflict()
                            && !buffer.read_only() && buffer.len() <= 4 * 1024 * 1024,
                        ui::t("Save the POM and resolve any conflicts before editing.")
                    );
                    anyhow::Ok((buffer.text(), buffer.version()))
                })?;
                let module = pom.path.as_std_path().parent().context("Missing module")?;
                let directory = folder.path.as_std_path().strip_prefix(module)?.to_owned();
                let (edit, old) = cx.background_spawn(async move {
                    let edit = directory_edit::preview(&text, role, &directory)?;
                    let old = text.get(edit.range.clone()).context("Invalid edit")?.to_owned();
                    anyhow::Ok((edit, old))
                }).await?;
                let preview = format!(
                    "{} · {}\n\n{}+ {}\n\n{}",
                    pom.path.as_std_path().display(), role.label(),
                    if old.is_empty() { String::new() } else {format!("− {old}\n")},
                    edit.replacement.trim(),
                    ui::t("This changes the Maven build for the module. Review the edit in the POM and resync after saving.")
                );
                let answer = cx.update(|window, cx| window.prompt(
                    gpui::PromptLevel::Warning, ui::t("Edit Maven build directory?"), Some(&preview),
                    &[gpui::PromptButton::new(ui::t("Edit POM")),
                      gpui::PromptButton::cancel(ui::t("Cancel"))], cx
                ))?;
                if answer.await? != 0 {return anyhow::Ok(());}
                let item = original.update(cx, |_, window, cx| {
                    owner.update(cx, |workspace, cx| workspace.open_path(pom.clone(), None, true, window, cx))
                })??.await?;
                let editor = item.downcast::<editor::Editor>().context("Expected POM editor")?;
                cx.update(|_, cx| {
                    check(&project, &pom, &folder, cx)?;
                    let changed = ui::t("The POM changed. Request another preview.");
                    ensure!(editor.read(cx).buffer().read(cx).as_singleton().as_ref() == Some(&buffer), changed);
                    buffer.update(cx, |buffer, cx| {
                        ensure!(!buffer.read_only() && !buffer.has_conflict() && !buffer.is_dirty()
                            && buffer.version() == version && buffer.file().is_some_and(|file| {
                                file.path() == &pom.path && file.worktree_id(cx) == pom.worktree_id
                                    && file.disk_state().exists()
                            }), changed);
                        buffer.edit([(edit.range, edit.replacement)], None, cx);
                        anyhow::Ok(())
                    })
                })??;
                original.update(cx, |_, window, _| window.activate_window())?;
                anyhow::Ok(())
            }.await;
            if let Err(error) = result {
                this.update(cx, |this, cx| this.error(ui::t("Cannot edit this directory."), error, cx)).log_err();
            }
        }).detach();
    }
}
