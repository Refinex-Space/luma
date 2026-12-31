use anyhow::{Result, ensure};
use futures::channel::oneshot;
use gpui::{
    Bounds, DismissEvent, Entity, EventEmitter, FocusHandle, Focusable, FontWeight, KeyDownEvent,
    PathPromptOptions, Role, ScrollHandle, Subscription, Task, actions,
};
use project::{
    Project,
    java_project::JavaCompilerSettings,
    java_runtime::{
        JavaHomes, JdkCompatibilityIssue, JdkInstallation, JdkInventory, JdkPreview, JdkRole,
        JdkSource, compatibility_issue, inspect_jdk, installer, jdk_settings, resolve_jdk,
        scan_jdks,
    },
};
use settings::{JdkSettingsContent, SettingsStore};
use std::{
    cell::Cell,
    collections::BTreeSet,
    path::{Component, Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};
use ui::{
    ContextMenu, DropdownMenu, DropdownStyle, Modal, ModalHeader, Tooltip, WithScrollbar,
    prelude::*,
};
use ui_input::InputField;
use util::ResultExt as _;
use workspace::{DismissDecision, ModalView, Workspace};

mod structure;
#[cfg(test)]
mod tests;
#[cfg(feature = "test-support")]
pub(crate) use structure::PreviewSize;
#[cfg(feature = "test-support")]
pub use structure::ProjectStructurePreview;
pub(crate) use structure::preview_size;
pub(super) use structure::{observe_service_failures, open_structure};

actions!(
    jdk,
    [
        /// Opens the JDK manager for installed SDKs and project toolchains.
        OpenManager,
    ]
);

pub(super) fn open(
    workspace: &mut Workspace,
    _: &OpenManager,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let project = workspace.project().clone();
    let active = workspace.active_project_path(cx).and_then(|path| {
        let tree = project.read(cx).worktree_for_id(path.worktree_id, cx)?;
        let tree = tree.read(cx);
        (tree.is_visible() && tree.is_local() && !tree.is_single_file())
            .then(|| tree.abs_path().to_path_buf())
    });
    workspace.toggle_modal(window, cx, |window, cx| {
        let mut manager = JdkManager::new(project, window, cx);
        manager.root = active;
        manager
    });
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Page {
    Installed,
    Project,
    Download,
}

struct JdkManager {
    structure: Option<structure::Structure>,
    project: Entity<Project>,
    focus: FocusHandle,
    scroll: ScrollHandle,
    page: Page,
    settings: JdkSettingsContent,
    excluded_roots: Vec<PathBuf>,
    inventory: Option<JdkInventory>,
    preview: Option<JdkPreview>,
    scan: Option<Task<()>>,
    root: Option<PathBuf>,
    module: Entity<InputField>,
    run: Entity<InputField>,
    major: u32,
    release: Option<installer::JdkDownload>,
    transfer: Option<Task<()>>,
    downloaded: Option<u64>,
    saving: bool,
    status: Option<(String, Color)>,
}

impl EventEmitter<DismissEvent> for JdkManager {}

impl Focusable for JdkManager {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl ModalView for JdkManager {
    fn fade_out_background(&self) -> bool {
        true
    }

    fn on_before_dismiss(&mut self, _: &mut Window, cx: &mut Context<Self>) -> DismissDecision {
        if self.transfer.is_some() {
            self.page = Page::Download;
            self.status = Some((
                ui::t("Cancel the download or wait for it to finish.").into(),
                Color::Warning,
            ));
            cx.notify();
        }
        DismissDecision::Dismiss(!self.saving && self.transfer.is_none())
    }
}

fn roots(project: &Project, cx: &App) -> Vec<PathBuf> {
    project
        .worktrees(cx)
        .filter(|tree| tree.read(cx).is_local())
        .map(|tree| tree.read(cx).abs_path().to_path_buf())
        .collect()
}

fn module_path(root: &Path, input: &str) -> Result<PathBuf> {
    let path = Path::new(input.trim());
    ensure!(
        !path.as_os_str().is_empty()
            && path
                .components()
                .all(|part| matches!(part, Component::Normal(_))),
        ui::t("Enter a directory relative to the project root.")
    );
    Ok(root.join(path))
}

impl JdkManager {
    fn new(project: Entity<Project>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut field = |label: &'static str, hint: &'static str| {
            let input = cx.new(|cx| InputField::new(window, cx, hint).label(label).tab_index(0));
            let manager = cx.weak_entity();
            input
                .read(cx)
                .editor()
                .clone()
                .subscribe(
                    Box::new(move |_, _, cx| {
                        manager.update(cx, |_, cx| cx.notify()).log_err();
                    }),
                    window,
                    cx,
                )
                .detach();
            input
        };
        let module = field(
            ui::t("Module directory"),
            ui::t("Relative path, e.g. services/api"),
        );
        let run = field(ui::t("Java task"), ui::t("Exact task label"));
        cx.observe_global::<SettingsStore>(|this, cx| {
            let settings = jdk_settings(cx);
            if this.saving || this.settings_modified() {
                return;
            }
            if let Some(structure) = &mut this.structure {
                structure.saved = settings.clone();
            }
            if settings != this.settings {
                this.settings = settings;
                this.refresh(cx);
            } else {
                this.refresh_build_tools(cx);
            }
        })
        .detach();
        cx.observe(&project, |this, project, cx| {
            if roots(project.read(cx), cx) != this.excluded_roots {
                this.refresh(cx);
            } else {
                cx.notify();
            }
        })
        .detach();
        let mut this = Self {
            structure: None,
            project,
            focus: cx.focus_handle(),
            scroll: ScrollHandle::new(),
            page: Page::Installed,
            settings: jdk_settings(cx),
            excluded_roots: Vec::new(),
            inventory: None,
            preview: None,
            scan: None,
            root: None,
            module,
            run,
            major: 25,
            release: None,
            transfer: None,
            downloaded: None,
            saving: false,
            status: None,
        };
        this.refresh(cx);
        this
    }

    fn refresh(&mut self, cx: &mut Context<Self>) {
        self.excluded_roots = roots(self.project.read(cx), cx);
        let excluded_roots = self.excluded_roots.clone();
        let settings = self.settings.clone();
        let preview = self.structure.as_ref().and(self.root.clone()).map(|root| {
            (
                JavaHomes::for_settings(cx, &settings, excluded_roots.clone()),
                root,
            )
        });
        self.preview = None;
        self.refresh_build_tools(cx);
        let scan = cx.background_spawn(async move {
            let inventory = scan_jdks(&settings, &excluded_roots);
            let preview = preview.map(|(homes, root)| homes.project_preview(&root));
            (inventory, preview)
        });
        self.scan = Some(cx.spawn(async move |this, cx| {
            let (inventory, preview) = scan.await;
            this.update(cx, |this, cx| {
                this.inventory = Some(inventory);
                this.preview = preview;
                this.scan = None;
                cx.notify();
            })
            .log_err();
        }));
        cx.notify();
    }

    fn error(&mut self, operation: &'static str, error: anyhow::Error, cx: &mut Context<Self>) {
        let technical = format!("{error:#}");
        self.status = Some((format!("{operation} {}", ui::t(&technical)), Color::Error));
        cx.notify();
    }

    fn save(
        &mut self,
        cx: &mut Context<Self>,
        notice: Option<&'static str>,
        edit: impl FnOnce(&mut JdkSettingsContent) -> Result<()> + Send + 'static,
    ) {
        if self.saving {
            return;
        }
        if self.structure.is_some() {
            let mut draft = self.settings.clone();
            match edit(&mut draft) {
                Ok(()) => {
                    self.settings = draft;
                    self.status = notice.map(|message| (message.into(), Color::Muted));
                    self.refresh(cx);
                }
                Err(error) => self.error(ui::t("Could not save JDK settings."), error, cx),
            }
            return;
        }
        self.write_settings(cx, notice, move |settings, _| edit(settings));
    }

    fn write_settings(
        &mut self,
        cx: &mut Context<Self>,
        notice: Option<&'static str>,
        edit: impl FnOnce(&mut JdkSettingsContent, &App) -> Result<()> + Send + 'static,
    ) {
        self.saving = true;
        self.status = None;
        cx.notify();
        // Apply the change to the queued writer's copy so another window's edits survive.
        let (sender, receiver) = oneshot::channel();
        let installations = self.installation_edits();
        let project = self.project.downgrade();
        let completion = cx
            .global::<SettingsStore>()
            .update_settings_file_with_completion(
                self.project.read(cx).fs().clone(),
                move |content, cx| {
                    let mut settings = content.jdk.clone().unwrap_or_default();
                    let result = edit(&mut settings, cx).and_then(|()| {
                        let changed = content.jdk.as_ref().is_some_and(|old| old != &settings)
                            || content.jdk.is_none() && settings != JdkSettingsContent::default();
                        let builds =
                            structure::apply_installations(content, &installations, &project, cx)?;
                        if changed {
                            content.jdk = Some(settings);
                        }
                        Ok(changed || builds)
                    });
                    if sender.send(result).is_err() {
                        log::debug!("JDK settings view closed during update");
                    }
                },
            );
        cx.spawn(async move |this, cx| {
            let result = async {
                completion.await??;
                receiver.await?
            }
            .await;
            this.update(cx, |this, cx| {
                this.saving = false;
                match result {
                    Ok(changed) => {
                        if changed && let Some(message) = notice {
                            this.status = Some((message.into(), Color::Muted));
                        }
                        this.settings_written(cx);
                        cx.notify();
                    }
                    Err(error) => {
                        this.cancel_deferred_reload();
                        let message = if this.structure.is_some() {
                            ui::t("Could not save settings")
                        } else {
                            ui::t("Could not save JDK settings.")
                        };
                        this.error(message, error, cx);
                    }
                }
            })
            .log_err();
        })
        .detach();
    }

    fn add(&mut self, cx: &mut Context<Self>) {
        let selection = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some(ui::t("Select JDK home").into()),
        });
        cx.spawn(async move |this, cx| {
            let result = async {
                let Some(home) = selection.await??.and_then(|paths| paths.into_iter().next())
                else {
                    return Ok(None);
                };
                let excluded = this.read_with(cx, |this, _| this.excluded_roots.clone())?;
                let installation = cx
                    .background_spawn(async move { inspect_jdk(&home, &excluded) })
                    .await?;
                Ok(Some(installation.home))
            }
            .await;
            this.update(cx, |this, cx| match result {
                Ok(Some(home)) => this.save(cx, None, move |settings| settings.register(&home)),
                Ok(None) => {}
                Err(error) => this.error(ui::t("Could not add this JDK."), error, cx),
            })
            .log_err();
        })
        .detach();
    }

    fn check_release(&mut self, cx: &mut Context<Self>) {
        self.status = None;
        self.release = None;
        let major = self.major;
        let client = cx.http_client();
        self.transfer = Some(cx.spawn(async move |this, cx| {
            let result = installer::latest(client, major).await;
            this.update(cx, |this, cx| {
                this.transfer = None;
                this.status = None;
                match result {
                    Ok(release) => this.release = Some(release),
                    Err(error) => {
                        this.error(ui::t("Could not check for Temurin updates."), error, cx)
                    }
                }
                cx.notify();
            })
            .log_err();
        }));
        cx.notify();
    }

    fn install(&mut self, cx: &mut Context<Self>) {
        let Some(release) = self.release.clone() else {
            return;
        };
        self.status = None;
        self.downloaded = Some(0);
        let client = cx.http_client();
        let bytes = Arc::new(AtomicU64::new(0));
        let installation = cx.background_spawn({
            let bytes = bytes.clone();
            async move {
                installer::install(client, release, move |received, _| {
                    bytes.store(received, Ordering::Relaxed);
                })
                .await
            }
        });
        self.transfer = Some(cx.spawn(async move |this, cx| {
            let mut installation = installation;
            let result = loop {
                let timer = cx.background_executor().timer(Duration::from_millis(150));
                match futures::future::select(installation, timer).await {
                    futures::future::Either::Left((result, _)) => break result,
                    futures::future::Either::Right((_, task)) => installation = task,
                }
                if this
                    .update(cx, |this, cx| {
                        let received = bytes.load(Ordering::Relaxed);
                        if this.downloaded != Some(received) {
                            this.downloaded = Some(received);
                            cx.notify();
                        }
                    })
                    .is_err()
                {
                    return;
                }
            };
            this.update(cx, |this, cx| {
                this.transfer = None;
                this.downloaded = None;
                match result {
                    Ok(home) => {
                        this.status = Some((
                            format!("{}  {}", ui::t("Installed"), home.display()),
                            Color::Success,
                        ));
                        this.release = None;
                        this.page = Page::Installed;
                        this.scroll.set_offset(Default::default());
                        this.refresh(cx);
                    }
                    Err(error) => this.error(ui::t("Could not install the JDK."), error, cx),
                }
            })
            .log_err();
        }));
        cx.notify();
    }
}

#[derive(Clone)]
struct Scope {
    root: PathBuf,
    module: Option<PathBuf>,
    run: Option<String>,
}

impl Scope {
    fn assign(
        &self,
        settings: &mut JdkSettingsContent,
        role: JdkRole,
        home: Option<&Path>,
    ) -> Result<()> {
        settings.assign(
            &self.root,
            self.module.as_deref(),
            role.key(),
            self.run.as_deref(),
            home,
        )
    }
}

fn source_name(source: JdkSource) -> &'static str {
    match source {
        JdkSource::Manual => ui::t("Added manually"),
        JdkSource::Managed => ui::t("Managed by Luma"),
        JdkSource::Bundled => ui::t("Bundled"),
        JdkSource::Environment => ui::t("Environment"),
        JdkSource::System => ui::t("System"),
        JdkSource::Configured => ui::t("Configured"),
    }
}

fn role_name(role: JdkRole, module: bool) -> &'static str {
    match role {
        JdkRole::Project => ui::t("Project SDK"),
        JdkRole::Module => ui::t("Module SDK"),
        JdkRole::Compiler if module => ui::t("Module compiler"),
        JdkRole::Compiler => ui::t("Java compiler"),
        JdkRole::MavenImporter => ui::t("Maven importer JDK"),
        JdkRole::MavenRunner => ui::t("Maven runner JDK"),
        JdkRole::Gradle => ui::t("Gradle JVM"),
        JdkRole::MavenToolchain => ui::t("Maven toolchains"),
        JdkRole::Jdtls => ui::t("JDT LS (JDK 25)"),
        JdkRole::Spring => ui::t("Spring Tools (JDK 21+)"),
        JdkRole::Run => ui::t("Task JDK"),
    }
}

fn heading(label: &'static str, cx: &App) -> Div {
    div()
        .border_b_1()
        .border_color(cx.theme().colors().border_variant)
        .pt_2()
        .pb_1()
        .child(Label::new(label).weight(FontWeight::SEMIBOLD))
}

fn detail(text: impl Into<SharedString>, color: Color) -> Label {
    let label = Label::new(text).size(LabelSize::Small);
    if color == Color::Muted {
        label.alpha(0.8)
    } else {
        label.color(color)
    }
}

fn conflict_message(jdk: &JdkInstallation, role: JdkRole, level: Option<u32>) -> Option<String> {
    let major = jdk.major.to_string();
    Some(match compatibility_issue(jdk, role, level)? {
        JdkCompatibilityIssue::Architecture => {
            ui::t("JDK architecture {arch} does not match this computer ({host}).")
                .replace("{arch}", &jdk.architecture)
                .replace("{host}", std::env::consts::ARCH)
        }
        JdkCompatibilityIssue::Platform => {
            ui::t("This JDK is not compatible with {os}.").replace("{os}", std::env::consts::OS)
        }
        JdkCompatibilityIssue::Jdtls => {
            ui::t("JDT LS requires JDK 25. JDK {major} is selected.").replace("{major}", &major)
        }
        JdkCompatibilityIssue::Spring => {
            ui::t("Spring Tools requires JDK 21 or newer. JDK {major} is selected.")
                .replace("{major}", &major)
        }
        JdkCompatibilityIssue::LanguageLevel => {
            ui::t("JDK {major} does not support language level {level}.")
                .replace("{major}", &major)
                .replace("{level}", &level?.to_string())
        }
    })
}

struct RowFocus {
    handle: FocusHandle,
    bounds: Cell<Option<Bounds<Pixels>>>,
    _subscription: Subscription,
}

impl RowFocus {
    fn new(scroll: ScrollHandle, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let handle = cx.focus_handle();
        let subscription = cx.on_focus_in(&handle, window, move |this, window, cx| {
            let Some(row) = this.bounds.get() else { return };
            let viewport = scroll.bounds();
            let inset = px(4.);
            let delta =
                if row.top() < viewport.top() + inset || row.size.height > viewport.size.height {
                    viewport.top() + inset - row.top()
                } else if row.bottom() > viewport.bottom() - inset {
                    viewport.bottom() - inset - row.bottom()
                } else {
                    return;
                };
            let mut offset = scroll.offset();
            offset.y += delta;
            scroll.set_offset(offset);
            // The focus listener runs during drawing, when Window::refresh is suppressed.
            window.defer(cx, |window, _| window.refresh());
        });
        Self {
            handle,
            bounds: Cell::new(None),
            _subscription: subscription,
        }
    }
}

fn menu<T: Clone + 'static>(
    options: impl IntoIterator<Item = (String, bool, T)>,
    window: &mut Window,
    cx: &mut Context<JdkManager>,
    select: impl Fn(&mut JdkManager, T, &mut Window, &mut Context<JdkManager>) + Clone + 'static,
) -> Entity<ContextMenu> {
    let manager = cx.weak_entity();
    ContextMenu::build(window, cx, |mut menu, _, _| {
        for (label, selected, value) in options {
            let manager = manager.clone();
            let select = select.clone();
            let entry = ui::ContextMenuEntry::new(label.clone())
                .toggleable(IconPosition::End, selected)
                .handler(move |window, cx| {
                    manager
                        .update(cx, |this, cx| select(this, value.clone(), window, cx))
                        .log_err();
                });
            menu = menu.item(entry.when(label.chars().count() > 42, |entry| {
                entry.documentation_aside(ui::DocumentationSide::Right, move |_| {
                    Label::new(label.clone())
                        .size(LabelSize::Small)
                        .into_any_element()
                })
            }));
        }
        menu
    })
}

fn setting_row(label: &'static str, control: DropdownMenu, window: &Window) -> Div {
    let narrow = window.viewport_size().width < px(670.);
    let row = if narrow { v_flex() } else { h_flex() };
    row.w_full()
        .flex_none()
        .gap_1()
        .child(
            div()
                .when(!narrow, |view| view.w(px(178.)).flex_none())
                .child(Label::new(label)),
        )
        .child(
            div()
                .min_w_0()
                .when(!narrow, |view| view.flex_1())
                .child(control),
        )
}

fn dropdown(
    id: &'static str,
    label: &'static str,
    display: String,
    menu: Entity<ContextMenu>,
) -> DropdownMenu {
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
    .tab_index(0)
}

impl JdkManager {
    fn focus_row(
        &self,
        id: impl Into<ElementId>,
        row: Div,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        // A row can wrap at narrow widths or grow when a conflict is present.
        let focus = window.use_keyed_state((id.into(), "jdk-focus"), cx, |window, cx| {
            RowFocus::new(self.scroll.clone(), window, cx)
        });
        div()
            .w_full()
            .flex_none()
            .track_focus(&focus.read(cx).handle)
            .on_children_prepainted(move |bounds, _, cx| {
                focus.read(cx).bounds.set(bounds.first().copied());
            })
            .child(row)
    }

    fn installation(&self, path: &Path) -> Option<&JdkInstallation> {
        self.inventory.as_ref()?.installation(path)
    }

    fn installations(&self) -> &[JdkInstallation] {
        self.inventory
            .as_ref()
            .map_or(&[], |inventory| &inventory.installations)
    }

    fn assign(
        &mut self,
        target: Option<(Scope, JdkRole)>,
        home: Option<PathBuf>,
        cx: &mut Context<Self>,
    ) {
        let notice = match &target {
            Some((_, JdkRole::Jdtls)) => {
                Some(ui::t("The new JDK takes effect when JDT LS restarts."))
            }
            Some((_, JdkRole::Spring)) => Some(ui::t(
                "The new JDK takes effect when Spring Tools restarts.",
            )),
            _ => None,
        };
        self.save(cx, notice, move |settings| match target {
            Some((scope, role)) => scope.assign(settings, role, home.as_deref()),
            None => settings.set_default(home.as_deref()),
        });
    }

    fn render_binding(
        &self,
        binding: Option<(&Scope, JdkRole)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let (label, id, selected, level, inherited) = match binding {
            Some((scope, role)) => {
                let selection = resolve_jdk(
                    &self.settings,
                    &scope.root,
                    scope.module.as_deref(),
                    role,
                    scope.run.as_deref(),
                );
                let id = if role == JdkRole::Compiler && scope.module.is_some() {
                    "module-compiler"
                } else {
                    role.key()
                };
                (
                    role_name(role, scope.module.is_some()),
                    id,
                    selection.home,
                    selection.language_level,
                    selection.inherited,
                )
            }
            None => (
                ui::t("Default JDK"),
                "default-jdk",
                self.settings.default.as_ref().map(PathBuf::from),
                None,
                false,
            ),
        };
        let fallback = match binding {
            Some((_, JdkRole::Project | JdkRole::Module | JdkRole::Run | JdkRole::Compiler)) => {
                ui::t("Inherit")
            }
            _ => ui::t("Automatic"),
        };
        let installation = selected.as_ref().and_then(|path| self.installation(path));
        let display = match (installation, selected.as_ref()) {
            (Some(jdk), _) => {
                let prefix = if inherited {
                    format!("{fallback} · ")
                } else {
                    String::new()
                };
                format!(
                    "{prefix}{} · {} · {}",
                    jdk.version,
                    jdk.vendor,
                    jdk.home.display()
                )
            }
            (_, Some(home)) => home.display().to_string(),
            _ => fallback.to_owned(),
        };
        let options = std::iter::once((fallback.to_owned(), inherited || selected.is_none(), None))
            .chain(self.installations().iter().map(|jdk| {
                (
                    format!(
                        "{} · {} · {} · {}",
                        jdk.version,
                        jdk.vendor,
                        jdk.architecture,
                        jdk.home.display()
                    ),
                    !inherited && installation.is_some_and(|selected| selected.home == jdk.home),
                    Some(jdk.home.clone()),
                )
            }));
        let target = binding.map(|(scope, role)| (scope.clone(), role));
        let menu = menu(options, window, cx, move |this, home, _, cx| {
            this.assign(target.clone(), home, cx);
        });
        let conflict = match (binding, installation, selected.as_ref()) {
            (_, None, Some(path)) if self.scan.is_none() => {
                Some(format!("{}  {}", ui::t("JDK unavailable"), path.display()))
            }
            (target, Some(jdk), _) => {
                let role = target.map_or(JdkRole::Project, |(_, role)| role);
                conflict_message(jdk, role, level)
            }
            _ => None,
        };
        let mut control = dropdown(id, label, display, menu).disabled(self.busy());
        if let Some(message) = &conflict {
            control = control.aria_description(message.clone());
        }
        let row = v_flex()
            .debug_selector(move || format!("jdk-binding-{id}"))
            .w_full()
            .gap_1()
            .flex_none()
            .child(setting_row(label, control, window))
            .when_some(self.binding_detail(binding), |row, (caption, color)| {
                row.child(detail(caption, color))
            })
            .when_some(conflict, |row, message| {
                row.child(detail(message, Color::Warning))
            });
        self.focus_row(id, row, window, cx)
    }

    fn render_installed(&self, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let mut view = v_flex()
            .w_full()
            .flex_none()
            .gap_2()
            .child(
                h_flex()
                    .w_full()
                    .flex_wrap()
                    .gap_2()
                    .justify_between()
                    .child(
                        Label::new(format!(
                            "{} ({})",
                            ui::t("Installed JDKs"),
                            self.installations().len()
                        ))
                        .weight(FontWeight::SEMIBOLD),
                    )
                    .child(
                        h_flex()
                            .gap_1()
                            .child(
                                Button::new("scan-jdks", ui::t("Rescan"))
                                    .tab_index(0_isize)
                                    .loading(self.scan.is_some())
                                    .disabled(self.scan.is_some())
                                    .on_click(cx.listener(|this, _, _, cx| this.refresh(cx))),
                            )
                            .child(
                                Button::new("add-jdk", ui::t("Add JDK…"))
                                    .tab_index(0_isize)
                                    .start_icon(
                                        Icon::new(IconName::FolderOpen).size(IconSize::Small),
                                    )
                                    .style(ButtonStyle::Outlined)
                                    .disabled(self.saving)
                                    .on_click(cx.listener(|this, _, _, cx| this.add(cx))),
                            ),
                    ),
            )
            .child(self.render_binding(None, window, cx));
        if self.inventory.is_none() {
            return view.child(LoadingLabel::new(ui::t("Scanning for JDKs")));
        }
        if self.installations().is_empty() {
            view = view.child(detail(
                ui::t("No JDKs found. Add a local JDK or download Temurin."),
                Color::Muted,
            ));
        }
        // A manually registered directory can disappear between scans. It still
        // needs its own remove button, but must not be offered as a new binding.
        let missing = self.settings.homes.iter().flatten().filter_map(|path| {
            let home = Path::new(path);
            (self.scan.is_none() && !self.installations().iter().any(|jdk| jdk.home == home))
                .then_some((home.to_owned(), None))
        });
        let entries = self
            .installations()
            .iter()
            .map(|jdk| (jdk.home.clone(), Some(jdk)))
            .chain(missing);
        for (index, (home, jdk)) in entries.enumerate() {
            let default = self.settings.default.as_deref().map(Path::new) == Some(home.as_path());
            let uses = self.settings.uses(&home);
            let blocked = default || !uses.is_empty();
            let help = if blocked {
                ui::t("Reassign the JDK before removing it.")
            } else {
                ui::t("Remove from this list and keep the files on disk.")
            };
            let path = home.display().to_string();
            let row = v_flex()
                .w_full()
                .flex_none()
                .py_2()
                .gap_1()
                .border_t_1()
                .border_color(cx.theme().colors().border_variant)
                .child(
                    h_flex()
                        .w_full()
                        .gap_2()
                        .when_some(jdk, |row, jdk| {
                            row.child(
                                Label::new(format!("JDK {}", jdk.major))
                                    .weight(FontWeight::SEMIBOLD),
                            )
                            .child(Label::new(jdk.vendor.clone()).truncate().flex_1())
                        })
                        .when(jdk.is_none(), |row| {
                            row.child(
                                Label::new(ui::t("JDK unavailable"))
                                    .color(Color::Warning)
                                    .flex_1(),
                            )
                        })
                        .when(default, |row| {
                            row.child(detail(ui::t("Default"), Color::Accent))
                        })
                        .child(
                            IconButton::new(("remove-jdk", index), IconName::SquareMinus)
                                .aria_label(format!("{} {}", ui::t("Remove JDK"), path))
                                .tooltip(Tooltip::text(help))
                                .tab_index(0_isize)
                                .disabled(self.saving || blocked)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    let home = home.clone();
                                    this.save(cx, None, move |settings| settings.remove(&home));
                                })),
                        ),
                )
                .when_some(jdk, |row, jdk| {
                    row.child(detail(
                        format!(
                            "{} · {} · {}",
                            jdk.version,
                            jdk.architecture,
                            source_name(jdk.source)
                        ),
                        Color::Muted,
                    ))
                })
                .child(
                    div()
                        .id(("jdk-path", index))
                        .tooltip(Tooltip::text(path.clone()))
                        .child(detail(path, Color::Muted).truncate_middle()),
                )
                .when(!uses.is_empty(), |row| {
                    row.child(detail(
                        format!("{}  {}", ui::t("Used by"), uses.join(", ")),
                        Color::Accent,
                    ))
                });
            view = view.child(self.focus_row(("jdk-home", index), row, window, cx));
        }
        if let Some(inventory) = &self.inventory {
            view = view.children(
                inventory
                    .problems
                    .iter()
                    .map(|message| detail(message.clone(), Color::Warning)),
            );
        }
        view
    }

    fn render_level(&self, scope: &Scope, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let module = scope.module.is_some();
        let role = if module {
            JdkRole::Module
        } else {
            JdkRole::Project
        };
        let current = resolve_jdk(
            &self.settings,
            &scope.root,
            scope.module.as_deref(),
            role,
            None,
        );
        let project = self
            .settings
            .projects
            .as_ref()
            .and_then(|projects| projects.get(scope.root.to_str()?));
        let explicit = match &scope.module {
            Some(path) => project.and_then(|project| {
                let relative = path
                    .strip_prefix(&scope.root)
                    .ok()?
                    .to_str()?
                    .replace('\\', "/");
                project.modules.as_ref()?.get(&relative)?.language_level
            }),
            None => project.and_then(|project| project.language_level),
        };
        let label = if module {
            ui::t("Module language level")
        } else {
            ui::t("Language level")
        };
        let id = if module {
            "module-level"
        } else {
            "project-level"
        };
        let fallback = if module {
            ui::t("Inherit")
        } else {
            ui::t("Automatic")
        };
        let display = match (explicit, current.language_level) {
            (Some(level), _) => level.to_string(),
            (_, Some(level)) => format!("{fallback} · {level}"),
            _ => fallback.to_owned(),
        };
        let maximum = self
            .installations()
            .iter()
            .map(|jdk| jdk.major)
            .max()
            .unwrap_or(25)
            .clamp(25, 99);
        let options = std::iter::once((fallback.to_owned(), explicit.is_none(), None)).chain(
            (8..=maximum)
                .rev()
                .map(|level| (level.to_string(), Some(level) == explicit, Some(level))),
        );
        let scope = scope.clone();
        let menu = menu(options, window, cx, move |this, level, _, cx| {
            let scope = scope.clone();
            this.save(cx, None, move |settings| {
                settings.set_level(&scope.root, scope.module.as_deref(), level)
            });
        });
        let row = setting_row(
            label,
            dropdown(id, label, display, menu).disabled(self.saving),
            window,
        );
        self.focus_row(id, row, window, cx)
    }

    fn render_scope_input(
        &self,
        module: bool,
        values: BTreeSet<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let (field, label, id) = if module {
            (&self.module, ui::t("Select module"), "select-module")
        } else {
            (&self.run, ui::t("Select task"), "select-task")
        };
        let current = field.read(cx).text(cx);
        let has_values = !values.is_empty();
        let options = values
            .into_iter()
            .map(|value| (value.clone(), current == value, value));
        let menu = menu(options, window, cx, move |this, value, window, cx| {
            let field = if module { &this.module } else { &this.run };
            field.update(cx, |input, cx| input.set_text(&value, window, cx));
            cx.notify();
        });
        let row = h_flex()
            .w_full()
            .gap_2()
            .items_end()
            .flex_wrap()
            .flex_none()
            .child(div().flex_1().min_w(px(192.)).child(field.clone()))
            .when(has_values, |view| {
                view.child(
                    DropdownMenu::new(id, label, menu)
                        .aria_label(label)
                        .tab_index(0)
                        .style(DropdownStyle::Outlined),
                )
            });
        self.focus_row(id, row, window, cx)
    }

    fn render_model(&self, scope: &Scope, models: &[JavaCompilerSettings]) -> Div {
        let role = if scope.module.is_some() {
            JdkRole::Module
        } else {
            JdkRole::Project
        };
        let selection = resolve_jdk(
            &self.settings,
            &scope.root,
            scope.module.as_deref(),
            role,
            None,
        );
        v_flex()
            .w_full()
            .gap_1()
            .flex_none()
            .children(models.iter().map(|model| {
                let source = model.source.as_deref().or(model.compliance.as_deref());
                let conflict = model
                    .vm_location
                    .as_ref()
                    .zip(selection.home.as_ref())
                    .is_some_and(|(actual, selected)| {
                        actual != selected
                            && !self
                                .installation(actual)
                                .zip(self.installation(selected))
                                .is_some_and(|(left, right)| left.home == right.home)
                    })
                    || source
                        .zip(selection.language_level)
                        .is_some_and(|(source, level)| {
                            source
                                .strip_prefix("1.")
                                .unwrap_or(source)
                                .parse::<u32>()
                                .is_ok_and(|actual| actual != level)
                        });
                let summary = format!(
                    "{} · {} → {} · {}",
                    ui::t("Imported Java model"),
                    source.unwrap_or("—"),
                    model.target.as_deref().unwrap_or("—"),
                    model
                        .vm_location
                        .as_ref()
                        .map(|path| path.display().to_string())
                        .unwrap_or_else(|| "—".into())
                );
                detail(
                    if conflict {
                        format!(
                            "{}  {summary}",
                            ui::t("Settings differ from the imported model.")
                        )
                    } else {
                        summary
                    },
                    if conflict {
                        Color::Warning
                    } else {
                        Color::Muted
                    },
                )
            }))
    }

    fn render_project(&self, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let project = self.project.read(cx);
        let mut roots = project
            .visible_worktrees(cx)
            .filter_map(|tree| {
                let tree = tree.read(cx);
                (tree.is_local() && !tree.is_single_file()).then(|| tree.abs_path().to_path_buf())
            })
            .collect::<Vec<_>>();
        for path in self
            .settings
            .projects
            .iter()
            .flat_map(|projects| projects.keys())
        {
            if !roots.contains(&PathBuf::from(path)) {
                roots.push(PathBuf::from(path));
            }
        }
        let Some(root) = self
            .root
            .as_ref()
            .filter(|root| roots.contains(root))
            .or_else(|| roots.first())
            .cloned()
        else {
            return v_flex().child(detail(
                ui::t("Open a local project to configure its JDKs."),
                Color::Muted,
            ));
        };
        let settings = self
            .settings
            .projects
            .as_ref()
            .and_then(|projects| projects.get(root.to_str()?));
        let mut modules = settings
            .and_then(|project| project.modules.as_ref())
            .into_iter()
            .flat_map(|modules| modules.keys().cloned())
            .collect::<BTreeSet<_>>();
        let runs = settings
            .and_then(|project| project.runs.as_ref())
            .into_iter()
            .flat_map(|runs| runs.keys().cloned())
            .collect();
        let module_text = self.module.read(cx).text(cx);
        let run = self.run.read(cx).text(cx);
        let module = module_path(&root, &module_text);
        let mut project_models = Vec::new();
        let mut module_models = Vec::new();
        for tree in project.visible_worktrees(cx) {
            let tree = tree.read(cx);
            if tree.abs_path().as_ref() != root || !tree.is_local() {
                continue;
            }
            for (_, state) in project.java_projects_for_worktree(tree.id()) {
                let Some(snapshot) = state.snapshot() else {
                    continue;
                };
                for imported in snapshot.modules() {
                    if imported.directory == root {
                        project_models.push(imported.compiler.clone());
                    } else if let Ok(relative) = imported.directory.strip_prefix(&root) {
                        modules.insert(relative.to_string_lossy().replace('\\', "/"));
                        if module.as_ref().ok() == Some(&imported.directory) {
                            module_models.push(imported.compiler.clone());
                        }
                    }
                }
            }
        }
        let options = roots
            .into_iter()
            .map(|path| (path.display().to_string(), path == root, path));
        let picker = menu(options, window, cx, |this, root, window, cx| {
            this.root = Some(root);
            this.module.update(cx, |field, cx| field.clear(window, cx));
            this.run.update(cx, |field, cx| field.clear(window, cx));
            this.status = None;
            cx.notify();
        });
        let scope = Scope {
            root,
            module: None,
            run: None,
        };
        let control = dropdown(
            "project-root",
            ui::t("Project"),
            scope.root.display().to_string(),
            picker,
        );
        let mut view = v_flex()
            .w_full()
            .flex_none()
            .gap_2()
            .child(self.focus_row(
                "project-root",
                setting_row(ui::t("Project"), control, window),
                window,
                cx,
            ))
            .child(self.render_binding(Some((&scope, JdkRole::Project)), window, cx))
            .child(self.render_level(&scope, window, cx))
            .child(self.render_binding(Some((&scope, JdkRole::Compiler)), window, cx))
            .when(!project_models.is_empty(), |view| {
                view.child(self.render_model(&scope, &project_models))
            })
            .child(heading(ui::t("Tools and services"), cx));
        for role in [
            JdkRole::MavenImporter,
            JdkRole::MavenRunner,
            JdkRole::MavenToolchain,
            JdkRole::Jdtls,
            JdkRole::Spring,
            JdkRole::Gradle,
        ] {
            view = view.child(self.render_binding(Some((&scope, role)), window, cx));
        }
        view = view
            .child(heading(ui::t("Module"), cx))
            .child(self.render_scope_input(true, modules, window, cx));
        if !module_text.trim().is_empty() {
            match module {
                Ok(module) => {
                    let scope = Scope {
                        module: Some(module),
                        ..scope.clone()
                    };
                    view = view
                        .child(self.render_binding(Some((&scope, JdkRole::Module)), window, cx))
                        .child(self.render_level(&scope, window, cx))
                        .child(self.render_binding(Some((&scope, JdkRole::Compiler)), window, cx))
                        .when(!module_models.is_empty(), |view| {
                            view.child(self.render_model(&scope, &module_models))
                        });
                }
                Err(error) => view = view.child(detail(error.to_string(), Color::Error)),
            }
        }
        view = view
            .child(heading(ui::t("Run configuration"), cx))
            .child(self.render_scope_input(false, runs, window, cx));
        if !run.trim().is_empty() {
            let scope = Scope {
                run: Some(run.trim().to_string()),
                ..scope
            };
            view = view.child(self.render_binding(Some((&scope, JdkRole::Run)), window, cx));
        }
        view
    }

    fn render_download(&self, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let options =
            [8, 11, 17, 21, 25].map(|major| (format!("JDK {major}"), self.major == major, major));
        let picker = menu(options, window, cx, |this, major, _, cx| {
            this.major = major;
            this.release = None;
            this.status = None;
            cx.notify();
        });
        let busy = self.transfer.is_some();
        let mut view = v_flex()
            .w_full()
            .flex_none()
            .gap_3()
            .child(heading("Eclipse Temurin", cx))
            .child(detail(
                format!(
                    "Eclipse Adoptium · {} · {}",
                    std::env::consts::OS,
                    std::env::consts::ARCH
                ),
                Color::Muted,
            ))
            .child(
                h_flex()
                    .gap_2()
                    .flex_wrap()
                    .child(
                        DropdownMenu::new("temurin-version", format!("JDK {}", self.major), picker)
                            .aria_label(ui::t("JDK version"))
                            .tab_index(0)
                            .disabled(busy),
                    )
                    .child(
                        Button::new("check-temurin", ui::t("Check for updates"))
                            .tab_index(0_isize)
                            .style(ButtonStyle::Outlined)
                            .loading(busy && self.downloaded.is_none())
                            .disabled(busy)
                            .on_click(cx.listener(|this, _, _, cx| this.check_release(cx))),
                    )
                    .when(busy, |row| {
                        row.child(
                            Button::new("cancel-download", ui::t("Cancel"))
                                .tab_index(0_isize)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.transfer = None;
                                    this.downloaded = None;
                                    this.status = Some((ui::t("Cancelled").into(), Color::Muted));
                                    cx.notify();
                                })),
                        )
                    }),
            )
            .child(detail(
                ui::t(
                    "New versions install alongside existing JDKs. Your selections stay unchanged.",
                ),
                Color::Muted,
            ));
        if let Some(release) = &self.release {
            let installed = self
                .installations()
                .iter()
                .any(|jdk| jdk.source == JdkSource::Managed && jdk.version == release.version);
            view = view
                .child(Label::new(format!(
                    "Temurin {} · {:.1} MiB",
                    release.version,
                    release.size as f64 / 1_048_576.0
                )))
                .child(
                    h_flex()
                        .gap_2()
                        .flex_wrap()
                        .child(
                            Button::new(
                                "install-temurin",
                                if installed {
                                    ui::t("Installed")
                                } else {
                                    ui::t("Download and install")
                                },
                            )
                            .tab_index(0_isize)
                            .style(ButtonStyle::OutlinedCustom(
                                cx.theme().colors().border_focused,
                            ))
                            .start_icon(Icon::new(IconName::Download).size(IconSize::Small))
                            .disabled(installed || busy)
                            .on_click(cx.listener(|this, _, _, cx| this.install(cx))),
                        )
                        .when_some(self.downloaded, |row, bytes| {
                            row.child(detail(
                                if bytes >= release.size {
                                    ui::t("Verifying and installing…").to_owned()
                                } else {
                                    format!(
                                        "{:.1} MiB · {}%",
                                        bytes as f64 / 1_048_576.0,
                                        bytes.saturating_mul(100) / release.size.max(1)
                                    )
                                },
                                Color::Muted,
                            ))
                        }),
                );
        }
        view
    }
}

impl Render for JdkManager {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.structure.is_some() {
            return self.render_structure(window, cx).into_any_element();
        }
        let body = match self.page {
            Page::Installed => self.render_installed(window, cx),
            Page::Project => self.render_project(window, cx),
            Page::Download => self.render_download(window, cx),
        };
        let tabs = h_flex()
            .w_full()
            .flex_none()
            .px_3()
            .pb_2()
            .gap_1()
            .flex_wrap()
            .border_b_1()
            .border_color(cx.theme().colors().border_variant)
            .children(
                [
                    (Page::Installed, "installed", ui::t("Installed")),
                    (Page::Project, "project", ui::t("Project")),
                    (Page::Download, "download", ui::t("Download")),
                ]
                .map(|(page, id, label)| {
                    Button::new(id, label)
                        .tab_index(0_isize)
                        .toggle_state(self.page == page)
                        .selected_label_color(Color::Default)
                        .when(self.page == page, |button| {
                            button.style(ButtonStyle::OutlinedCustom(
                                cx.theme().colors().border_focused,
                            ))
                        })
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.page = page;
                            this.scroll.set_offset(Default::default());
                            this.status = None;
                            cx.notify();
                        }))
                }),
            );
        let scroll = div()
            .flex_1()
            .min_h_0()
            .w_full()
            .relative()
            .vertical_scrollbar_for(&self.scroll, window, cx)
            .child(
                div()
                    .id("jdk-scroll")
                    .absolute()
                    .inset_0()
                    .size_full()
                    .overflow_y_scroll()
                    .track_scroll(&self.scroll)
                    .px_4()
                    .pb_3()
                    .child(body),
            );
        v_flex()
            .id("jdk-manager")
            .role(Role::Dialog)
            .aria_label(ui::t("JDK Manager"))
            .key_context("JdkManager")
            .track_focus(&self.focus)
            .tab_group()
            .w(px(680.))
            .max_w(window.viewport_size().width * 0.95)
            .h(px(570.))
            .max_h(window.viewport_size().height * 0.78)
            .elevation_3(cx)
            .overflow_hidden()
            .on_action(cx.listener(|_, _: &menu::Cancel, _, cx| cx.emit(DismissEvent)))
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                let modifiers = event.keystroke.modifiers;
                if event.keystroke.key == "tab"
                    && !modifiers.platform
                    && !modifiers.control
                    && !modifiers.alt
                {
                    if modifiers.shift {
                        window.focus_prev(cx);
                    } else {
                        window.focus_next(cx);
                    }
                    if !this.focus.contains_focused(window, cx) {
                        window.focus(&this.focus, cx);
                        window.focus_next(cx);
                    }
                    cx.stop_propagation();
                }
            }))
            .child(
                Modal::new("jdk-manager-modal", None)
                    .header(
                        ModalHeader::new()
                            .headline(ui::t("JDK Manager"))
                            .show_dismiss_button(true),
                    )
                    .child(tabs)
                    .child(scroll)
                    .when(self.saving, |view| {
                        view.child(
                            div()
                                .px_4()
                                .pb_2()
                                .child(detail(ui::t("Saving…"), Color::Muted)),
                        )
                    })
                    .when_some(self.status.as_ref(), |view, (text, color)| {
                        view.child(
                            div()
                                .id("jdk-status")
                                .px_4()
                                .pb_2()
                                .max_h(px(72.))
                                .overflow_y_scroll()
                                .child(detail(text.clone(), *color)),
                        )
                    }),
            )
            .into_any_element()
    }
}
