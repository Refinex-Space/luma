use super::build_tools::Access;
use super::*;
use project::{
    LspStoreEvent,
    java_project::{JavaImportProgress, JavaImportStatus},
    java_runtime::JdkOrigin,
    lsp_store::JavaServerStatus,
    spring::SpringStatus,
};
use settings::{SettingsContent, SettingsFile};
use std::collections::BTreeMap;
use workspace::{Toast, notifications::NotificationId};

fn import_message(progress: JavaImportProgress) -> String {
    match progress {
        JavaImportProgress::Discovering => ui::t("Discovering Java modules…").into(),
        JavaImportProgress::SourceRoots { modules } => {
            ui::t("Reading source roots for {count} Java modules…")
                .replace("{count}", &modules.to_string())
        }
        JavaImportProgress::Classpaths { completed, total } => format!(
            "{} · {completed}/{total}",
            ui::t("Resolving Java classpaths")
        ),
        JavaImportProgress::Verifying => ui::t("Checking Java module changes…").into(),
    }
}

#[derive(Default)]
pub(super) struct State {
    pub(super) edits: InstallationEdits,
    pub(super) repair: Option<JdkRole>,
    pub(super) busy: Option<Operation>,
    restart: Option<(Access, JdkRole)>,
    maven: Option<(gpui::EntityId, Subscription)>,
}

#[derive(Clone, Default)]
pub(in crate::jdk_manager) struct InstallationEdits {
    gradle: BTreeMap<PathBuf, InstallationEdit>,
    spring: Option<InstallationEdit>,
}

impl InstallationEdits {
    pub(super) fn is_empty(&self) -> bool {
        self.gradle.is_empty() && self.spring.is_none()
    }
}

#[derive(Clone)]
struct InstallationEdit {
    access: Access,
    previous: Option<PathBuf>,
    selected: Option<PathBuf>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Operation {
    Validate,
    SelectSpringJar,
    ValidateSpringJar,
    Restart,
    Import,
}

enum BuildReload {
    Maven(Box<project::maven::MavenReload>),
    Gradle(Arc<project::gradle::GradleImport>),
}

impl BuildReload {
    fn prompt(&self) -> (&'static str, Option<&Path>) {
        match self {
            Self::Gradle(request) => (ui::t("Reload Gradle project?"), Some(&request.executable)),
            Self::Maven(_) => (ui::t("Reload Maven project?"), None),
        }
    }
}

impl Operation {
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Validate => ui::t("Checking Gradle installation…"),
            Self::SelectSpringJar => {
                ui::t("Choose a trusted Spring Tools JAR outside the workspace.")
            }
            Self::ValidateSpringJar => ui::t("Checking Spring Tools JAR…"),
            Self::Restart => ui::t("Restarting language service…"),
            Self::Import => ui::t("Reloading project model…"),
        }
    }
}

fn changed() -> &'static str {
    ui::t("The selected project changed. Reopen Project Structure and try again.")
}

fn reload_prompt(
    title: &'static str,
    directory: &Path,
    executable: Option<&Path>,
    window: &mut Window,
    cx: &mut App,
) -> oneshot::Receiver<usize> {
    let mut message = directory.display().to_string();
    if let Some(executable) = executable {
        message.push_str(&format!("\n{}", executable.display()));
    }
    message.push_str("\n\n");
    message.push_str(ui::t(
        "Reloading can run build scripts, download dependencies and modify project files.",
    ));
    window.prompt(
        gpui::PromptLevel::Warning,
        title,
        Some(&message),
        &[
            gpui::PromptButton::new(ui::t("Reload")),
            gpui::PromptButton::cancel(ui::t("Cancel")),
        ],
        cx,
    )
}

fn configured(content: &SettingsContent, root: &Path) -> Option<PathBuf> {
    content
        .gradle_installations
        .as_ref()?
        .get(root.to_str()?)
        .map(PathBuf::from)
}

fn invalid_jar() -> &'static str {
    ui::t("Could not select Spring Tools. Choose a trusted JAR outside the workspace.")
}

pub(in crate::jdk_manager) fn apply_installations(
    content: &mut SettingsContent,
    edits: &InstallationEdits,
    owner: &WeakEntity<Project>,
    cx: &App,
) -> Result<bool> {
    if edits.is_empty() {
        return Ok(false);
    }
    let project = owner.upgrade().context(changed())?;
    let project = project.read(cx);
    let mut values = content.gradle_installations.clone().unwrap_or_default();
    for (root, edit) in &edits.gradle {
        ensure!(
            Access::read(project, edit.access.tree, &edit.access.root, cx).as_ref()
                == Some(&edit.access)
                && root.starts_with(&edit.access.root),
            "{}",
            changed()
        );
        ensure!(
            configured(content, root) == edit.previous,
            "{}",
            ui::t(
                "This Gradle installation changed in another window. Discard changes and try again."
            )
        );
        let key = root.to_str().context(changed())?;
        if let Some(path) = &edit.selected {
            values.insert(key.to_owned(), path.to_str().context(changed())?.to_owned());
        } else {
            values.remove(key);
        }
    }
    // Check every conflict before touching the writer's copy. A failed callback
    // still lets the settings queue serialize that copy.
    if let Some(edit) = &edits.spring {
        ensure!(
            Access::read(project, edit.access.tree, &edit.access.root, cx).as_ref()
                == Some(&edit.access)
                && edit
                    .selected
                    .as_ref()
                    .is_none_or(|path| project.find_worktree(path, cx).is_none()),
            "{}",
            changed()
        );
        project::spring::update_server_jar(
            content,
            edit.previous.as_deref(),
            edit.selected.as_deref(),
        )
        .context(ui::t(
            "The Spring Tools JAR changed in another window. Discard changes and try again.",
        ))?;
    }
    if !edits.gradle.is_empty() {
        content.gradle_installations = (!values.is_empty()).then_some(values);
    }
    Ok(true)
}

pub(crate) fn observe_service_failures(
    workspace: &mut Workspace,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let store = workspace.project().read(cx).lsp_store();
    cx.subscribe_in(
        &store,
        window,
        |workspace, _, event: &LspStoreEvent, _, cx| {
            let (tree, id, role) = match event {
                LspStoreEvent::JavaServerFailed {
                    worktree_id,
                    server_id,
                    role,
                } => (*worktree_id, *server_id, *role),
                LspStoreEvent::LanguageServerRemoved(id) => {
                    workspace
                        .dismiss_notification(&NotificationId::composite::<JdkManager>(id.0), cx);
                    return;
                }
                _ => return,
            };
            let project = workspace.project().read(cx);
            let Some(server) = project
                .java_servers(tree, cx)
                .into_iter()
                .find(|service| service.id == id && service.status == JavaServerStatus::Failed)
            else {
                return;
            };
            let Some(folder) = project.worktree_for_id(tree, cx) else {
                return;
            };
            let name = folder.read(cx).root_name_str();
            let duplicate = project
                .visible_worktrees(cx)
                .any(|other| other != folder && other.read(cx).root_name_str() == name);
            let label = if duplicate {
                folder.read(cx).abs_path().display().to_string()
            } else {
                name.to_owned()
            };
            let issue = if role == JdkRole::Jdtls {
                ui::t("JDT LS could not start.")
            } else {
                ui::t("Spring Tools could not start.")
            };
            let owner = cx.weak_entity();
            let notification = NotificationId::composite::<JdkManager>(id.0);
            let toast = Toast::new(notification, format!("{label} · {} · {issue}", server.name))
                .on_click(ui::t("Check JDK"), move |window, cx| {
                    owner
                        .update(cx, |workspace, cx| {
                            if workspace
                                .project()
                                .read(cx)
                                .java_servers(tree, cx)
                                .iter()
                                .any(|service| {
                                    service.id == id && service.status == JavaServerStatus::Failed
                                })
                            {
                                open_target(
                                    workspace,
                                    &OpenProjectStructure {
                                        target: Some(ProjectPath {
                                            worktree_id: tree,
                                            path: RelPath::empty_arc(),
                                        }),
                                        ..Default::default()
                                    },
                                    Some(role),
                                    window,
                                    cx,
                                );
                            }
                        })
                        .log_err();
                });
            workspace.show_toast(toast, cx);
        },
    )
    .detach();
}

impl JdkManager {
    pub(in crate::jdk_manager) fn settings_modified(&self) -> bool {
        self.structure.as_ref().is_some_and(|state| {
            state.saved != self.settings || !state.environment.edits.is_empty()
        })
    }

    pub(in crate::jdk_manager) fn installation_edits(&self) -> InstallationEdits {
        self.structure
            .as_ref()
            .map(|state| state.environment.edits.clone())
            .unwrap_or_default()
    }

    pub(super) fn gradle_draft(&self, root: &Path) -> Option<Option<&Path>> {
        self.structure
            .as_ref()?
            .environment
            .edits
            .gradle
            .get(root)
            .map(|edit| edit.selected.as_deref())
    }

    pub(super) fn stage_gradle_home(
        &mut self,
        root: PathBuf,
        home: Option<PathBuf>,
        cx: &mut Context<Self>,
    ) {
        let Some(access) = self.build_access(cx) else {
            return;
        };
        let Some(state) = self.structure.as_mut() else {
            return;
        };
        if self.saving || state.environment.busy.is_some() || !root.starts_with(&access.root) {
            return;
        }
        let previous = if let Some(edit) = state.environment.edits.gradle.get(&root) {
            edit.previous.clone()
        } else {
            cx.global::<SettingsStore>()
                .get_content_for_file(SettingsFile::User)
                .and_then(|c| configured(c, &root))
        };
        let validation = home.map(|home| {
            self.project.update(cx, |project, cx| {
                project.validate_gradle_home(root.clone(), home, cx)
            })
        });
        self.saving = true;
        state.environment.busy = Some(Operation::Validate);
        self.status = None;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let selected = match validation {
                Some(check) => check.await.map(Some),
                None => Ok(None),
            };
            this.update(cx, |this, cx| {
                this.saving = false;
                let valid = this.build_access(cx).as_ref() == Some(&access);
                let Some(state) = &mut this.structure else {
                    return;
                };
                state.environment.busy = None;
                match selected {
                    _ if !valid => this.status = Some((changed().into(), Color::Warning)),
                    Ok(value) if value == previous => {
                        state.environment.edits.gradle.remove(&root);
                    }
                    Ok(selected) => {
                        let edit = InstallationEdit { access, previous, selected };
                        state.environment.edits.gradle.insert(root, edit);
                    }
                    Err(_) => {
                        let message = ui::t(
                            "Choose a Gradle installation outside the workspace with an executable launcher and a Gradle core JAR."
                        );
                        this.status = Some((message.into(), Color::Error));
                    }
                }
                cx.notify();
            })
            .log_err();
        })
        .detach();
    }

    fn spring_draft(&self) -> Option<&InstallationEdit> {
        self.structure.as_ref()?.environment.edits.spring.as_ref()
    }

    fn spring_jar(&self, cx: &App) -> Option<PathBuf> {
        match self.spring_draft() {
            Some(edit) => edit.selected.clone(),
            None => project::spring::user_server_jar(cx),
        }
    }

    fn spring_edit(&self, cx: &App) -> Option<InstallationEdit> {
        if self.busy() || self.structure.as_ref()?.section != Section::Tools {
            return None;
        }
        let previous = match self.spring_draft() {
            Some(edit) => edit.previous.clone(),
            None => project::spring::user_server_jar(cx),
        };
        Some(InstallationEdit {
            access: self.build_access(cx)?,
            previous,
            selected: None,
        })
    }

    fn stage_spring_jar(&mut self, edit: InstallationEdit, cx: &mut Context<Self>) {
        if let Some(state) = &mut self.structure {
            state.environment.edits.spring = (edit.selected != edit.previous).then_some(edit);
            self.status = None;
            cx.notify();
        }
    }

    fn clear_spring_jar(&mut self, cx: &mut Context<Self>) {
        if let Some(edit) = self.spring_edit(cx) {
            self.stage_spring_jar(edit, cx);
        }
    }

    fn choose_spring_jar(&mut self, cx: &mut Context<Self>) {
        let Some(mut edit) = self.spring_edit(cx) else {
            return;
        };
        let Some(state) = &mut self.structure else {
            return;
        };
        let selection = cx.prompt_for_paths(PathPromptOptions {
            directories: false,
            files: true,
            multiple: false,
            prompt: Some(ui::t("Use trusted Spring Tools JAR").into()),
        });
        let fs = self.project.read(cx).fs().clone();
        let excluded = roots(self.project.read(cx), cx);
        self.saving = true;
        state.environment.busy = Some(Operation::SelectSpringJar);
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = async {
                let Some(path) = selection.await??.and_then(|paths| paths.into_iter().next())
                else {
                    return anyhow::Ok(None);
                };
                this.update(cx, |this, cx| {
                    ensure!(
                        this.build_access(cx).as_ref() == Some(&edit.access)
                            && roots(this.project.read(cx), cx) == excluded,
                        changed()
                    );
                    if let Some(state) = &mut this.structure {
                        state.environment.busy = Some(Operation::ValidateSpringJar);
                    }
                    cx.notify();
                    anyhow::Ok(())
                })??;
                project::spring::validate_server_jar(fs.as_ref(), &path, &excluded)
                    .await
                    .map(Some)
            }
            .await;
            this.update(cx, |this, cx| {
                this.saving = false;
                let Some(state) = &mut this.structure else {
                    return;
                };
                state.environment.busy = None;
                cx.notify();
                if state.section != Section::Tools || matches!(result, Ok(None)) {
                    return;
                }
                if this.build_access(cx).as_ref() != Some(&edit.access)
                    || roots(this.project.read(cx), cx) != excluded
                {
                    this.status = Some((changed().into(), Color::Warning));
                } else if let Ok(Some(path)) = result {
                    edit.selected = Some(path);
                    this.stage_spring_jar(edit, cx);
                } else {
                    this.status = Some((invalid_jar().into(), Color::Error));
                }
            })
            .log_err();
        })
        .detach();
    }

    pub(super) fn observe_environment(&mut self, cx: &mut Context<Self>) {
        self.observe_maven(cx);
        if let Some(trust) = TrustedWorktrees::try_get_global(cx) {
            cx.subscribe(&trust, |this, _, _, cx| {
                this.refresh_build_tools(cx);
                cx.notify();
            })
            .detach();
        }
        let lsp = self.project.read(cx).lsp_store();
        cx.subscribe(&lsp, |_, _, event: &LspStoreEvent, cx| {
            if matches!(
                event,
                LspStoreEvent::JavaServerFailed { .. }
                    | LspStoreEvent::LanguageServerAdded(..)
                    | LspStoreEvent::LanguageServerRemoved(_)
            ) {
                cx.notify();
            }
        })
        .detach();
    }

    fn observe_maven(&mut self, cx: &mut Context<Self>) {
        let Some(store) = self.project.read(cx).maven_store().cloned() else {
            return;
        };
        let Some(state) = &mut self.structure else {
            return;
        };
        if state
            .environment
            .maven
            .as_ref()
            .is_some_and(|(id, _)| *id == store.entity_id())
        {
            return;
        }
        let subscription = cx.observe(&store, |this, _, cx| {
            this.refresh_maven_build(cx);
            cx.notify();
        });
        state.environment.maven = Some((store.entity_id(), subscription));
    }

    pub(super) fn open_maven_settings(&mut self, directory: PathBuf, cx: &mut Context<Self>) {
        let Some(state) = &self.structure else {
            return;
        };
        let Some(owner) = state.owner.upgrade() else {
            return;
        };
        state
            .original
            .update(cx, |_, window, cx| {
                owner.update(cx, |workspace, cx| {
                    crate::open_maven_settings_for_root(workspace, directory, window, cx)
                });
            })
            .log_err();
    }

    pub(super) fn apply_settings(&mut self, restart: Option<JdkRole>, cx: &mut Context<Self>) {
        let Some(state) = self.structure.as_ref() else {
            return;
        };
        if self.saving || state.environment.busy.is_some() || !self.settings_modified() {
            return;
        }
        let previous = state.saved.clone();
        let next = self.settings.clone();
        let scoped = next.projects != previous.projects
            || restart.is_some()
            || !state.environment.edits.is_empty();
        let access = self.build_access(cx);
        if scoped && access.is_none() {
            self.status = Some((changed().into(), Color::Error));
            cx.notify();
            return;
        }
        let edits = &state.environment.edits;
        let approval = access.filter(|_| scoped);
        let project = self.project.downgrade();
        // The settings observer replaces a changed launcher. Unrelated edits
        // (such as a compiler JDK) still need the explicit restart.
        let reload = approval.clone().zip(restart).filter(|(access, role)| {
            *role != JdkRole::Spring
                || self
                    .project
                    .read(cx)
                    .spring_project(access.tree)
                    .is_none_or(|service| {
                        service.uses_launcher(self.spring_jar(cx).as_deref(), &next)
                    })
        });
        let mut checks = Vec::new();
        for (directory, edit) in &edits.gradle {
            if approval.as_ref() != Some(&edit.access) {
                self.status = Some((changed().into(), Color::Error));
                cx.notify();
                return;
            }
            if let Some(home) = &edit.selected {
                let validate = self.project.update(cx, |project, cx| {
                    project.validate_gradle_home(directory.clone(), home.clone(), cx)
                });
                checks.push((home.clone(), validate, changed()));
            }
        }
        let mut spring_roots = None;
        if let Some(edit) = &edits.spring {
            if approval.as_ref() != Some(&edit.access) {
                self.status = Some((changed().into(), Color::Error));
                cx.notify();
                return;
            }
            if let Some(path) = &edit.selected {
                let fs = self.project.read(cx).fs().clone();
                let excluded = roots(self.project.read(cx), cx);
                spring_roots = Some(excluded.clone());
                let validate = cx.background_spawn({
                    let path = path.clone();
                    async move {
                        project::spring::validate_server_jar(fs.as_ref(), &path, &excluded).await
                    }
                });
                checks.push((path.clone(), validate, invalid_jar()));
            }
        }
        self.saving = true;
        self.status = None;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let mut failure = None;
            for (expected, task, message) in checks {
                if task.await.as_ref().ok() != Some(&expected) {
                    failure = Some(message);
                    break;
                }
            }
            this.update(cx, |this, cx| {
                let stale = approval.as_ref().is_some_and(|access| {
                    this.build_access(cx).as_ref() != Some(access)
                });
                if failure.is_some() || stale {
                    this.saving = false;
                    this.status = Some((failure.unwrap_or_else(changed).into(), Color::Error));
                    cx.notify();
                    return;
                }
                if let Some(state) = &mut this.structure {
                    state.environment.restart = reload;
                }
                this.write_settings(cx, Some(ui::t("Project settings saved.")), move |current, cx| {
                    if let Some(access) = approval {
                        let owner = project.upgrade().context(changed())?;
                        ensure!(
                            Access::read(owner.read(cx), access.tree, &access.root, cx) == Some(access)
                                && spring_roots.as_ref().is_none_or(|excluded| roots(owner.read(cx), cx) == *excluded),
                            "{}",
                            changed()
                        );
                    }
                    if next != previous {
                        ensure!(
                            *current == previous,
                            "{}",
                            ui::t("JDK settings changed in another window. Discard changes and try again.")
                        );
                        *current = next;
                    }
                    Ok(())
                });
            })
            .log_err();
        })
        .detach();
    }

    pub(in crate::jdk_manager) fn cancel_deferred_reload(&mut self) {
        if let Some(state) = &mut self.structure {
            state.environment.restart = None;
        }
    }

    pub(in crate::jdk_manager) fn settings_written(&mut self, cx: &mut Context<Self>) {
        // The queue publishes the merged file while the observer is suppressed.
        // Read it back even for the standalone manager and Gradle-only edits.
        let applied = jdk_settings(cx);
        let matches_request = applied == self.settings;
        self.settings = applied;
        let restart = self.structure.as_mut().and_then(|state| {
            state.saved = self.settings.clone();
            state.environment.edits = Default::default();
            state.environment.restart.take()
        });
        self.refresh(cx);
        if let Some((access, role)) = restart {
            if !matches_request || self.build_access(cx).as_ref() != Some(&access) {
                self.status = Some((changed().into(), Color::Warning));
            } else {
                self.restart_service(role, cx);
            }
        }
    }
}

#[cfg(feature = "test-support")]
impl ProjectStructurePreview {
    pub fn stage_compiler(
        handle: AnyWindowHandle,
        target: ProjectPath,
        cx: &mut App,
    ) -> Result<()> {
        let handle = handle
            .downcast::<JdkManager>()
            .context("Missing Project Structure")?;
        handle.update(cx, |manager, _, cx| {
            let root = manager.root.clone().context("Missing project root")?;
            let sdk = resolve_jdk(&manager.settings, &root, None, JdkRole::Project, None)
                .home
                .context("Missing project SDK")?;
            manager.locate_service(Some(JdkRole::Spring), Some(&target), cx);
            manager.assign(
                Some((scope_for(&root, &root), JdkRole::Compiler)),
                Some(sdk),
                cx,
            );
            ensure!(manager.settings_modified(), "Compiler JDK not staged");
            Ok(())
        })?
    }

    pub fn apply_and_restart_spring(handle: AnyWindowHandle, cx: &mut App) -> Result<()> {
        let handle = handle
            .downcast::<JdkManager>()
            .context("Missing Project Structure")?;
        handle.update(cx, |manager, _, cx| {
            ensure!(
                !manager.busy() && manager.settings_modified(),
                "No pending JDK change"
            );
            manager.restart_service(JdkRole::Spring, cx);
            Ok(())
        })?
    }
}

impl JdkManager {
    pub(in crate::jdk_manager) fn busy(&self) -> bool {
        self.saving
            || self
                .structure
                .as_ref()
                .is_some_and(|state| state.environment.busy.is_some())
    }

    fn finish_operation(&mut self, access: &Access, outcome: Result<bool>, cx: &mut Context<Self>) {
        let Some(state) = &mut self.structure else {
            return;
        };
        state.environment.busy = None;
        if self.build_access(cx).as_ref() != Some(access) {
            self.status = Some((changed().into(), Color::Warning));
        } else {
            self.status = match outcome {
                Ok(true) => Some((ui::t("Project model reloaded.").into(), Color::Success)),
                Ok(false) => None,
                Err(error) => Some((error.to_string(), Color::Error)),
            };
        }
        self.observe_maven(cx);
        self.refresh_build_tools(cx);
        cx.notify();
    }

    fn restart_service(&mut self, role: JdkRole, cx: &mut Context<Self>) {
        if self.busy() {
            return;
        }
        if self.settings_modified() {
            self.apply_settings(Some(role), cx);
            return;
        }
        let Some(access) = self.build_access(cx) else {
            return;
        };
        if role == JdkRole::Spring
            && let Some(service) = self.project.read(cx).spring_project(access.tree)
        {
            if !matches!(
                service.status,
                SpringStatus::Ready
                    | SpringStatus::Incomplete
                    | SpringStatus::Failed(_)
                    | SpringStatus::Indexing
                    | SpringStatus::NotConfigured
            ) || self.spring_jar(cx).is_none()
            {
                return;
            }
            self.status = None;
            self.project.update(cx, |project, cx| {
                project.restart_spring_tools(access.tree, cx)
            });
            cx.notify();
            return;
        }
        let start = self.project.update(cx, |project, cx| {
            project.restart_java_language_server(access.tree, role, cx)
        });
        self.track_service_start(access, start, cx);
    }

    pub(super) fn resume_java(&mut self, access: &Access, cx: &mut Context<Self>) {
        let start = self.project.update(cx, |project, cx| {
            project.resume_java_language_server(access.tree, cx)
        });
        self.track_service_start(access.clone(), start, cx);
    }

    fn track_service_start(
        &mut self,
        access: Access,
        start: Task<Result<()>>,
        cx: &mut Context<Self>,
    ) {
        if let Some(state) = &mut self.structure {
            state.environment.busy = Some(Operation::Restart);
        }
        self.status = None;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let outcome = start.await.map(|()| false);
            this.update(cx, |this, cx| this.finish_operation(&access, outcome, cx))
                .log_err();
        })
        .detach();
    }

    pub(super) fn reload_build(
        &mut self,
        directory: PathBuf,
        gradle: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.busy() || self.settings_modified() {
            return;
        }
        let Some(access) = self.build_access(cx) else {
            return;
        };
        if !directory.starts_with(&access.root) {
            return;
        }
        let project = self.project.clone();
        self.status = None;
        if let Some(state) = &mut self.structure {
            state.environment.busy = Some(Operation::Import);
        }
        cx.notify();
        cx.spawn_in(window, async move |this, cx| {
            let outcome = async {
                let request = if gradle {
                    let task = project.update(cx, |project, cx| {
                        project.prepare_gradle_import(directory.clone(), cx)
                    });
                    let import = task.await.map_err(|_| {
                        let message = ui::t(
                            "Check the Gradle installation, Wrapper and JVM, then retry."
                        );
                        anyhow::anyhow!(message)
                    })?;
                    ensure!(import.root == directory, "{}", changed());
                    BuildReload::Gradle(import)
                } else {
                    let import = project.read_with(cx, |project, cx| {
                        project.prepare_maven_reload(access.tree, &directory, cx)
                    })?;
                    BuildReload::Maven(Box::new(import))
                };
                let approve = this.update_in(cx, |this, window, cx| {
                    this.check_reload(&access, cx)?;
                    let (title, executable) = request.prompt();
                    anyhow::Ok(reload_prompt(title, &directory, executable, window, cx))
                })??;
                if approve.await? != 0 {
                    return Ok(false);
                }
                this.read_with(cx, |this, cx| this.check_reload(&access, cx))??;
                match request {
                    BuildReload::Gradle(import) => {
                        let task = project.update(cx, |project, cx| {
                            project.import_prepared_gradle(import, cx)
                        });
                        task.await.map_err(|_| {
                            let message = ui::t(
                                "Gradle import failed. Check the build and reload it from the Gradle window."
                            );
                            anyhow::anyhow!(message)
                        })?;
                    }
                    BuildReload::Maven(import) => {
                        project
                            .update(cx, |project, cx| project.reload_maven_root(*import, cx))
                            .await?;
                    }
                }
                Ok(true)
            }
            .await;
            this.update(cx, |this, cx| this.finish_operation(&access, outcome, cx))
                .log_err();
        })
        .detach();
    }

    fn check_reload(&self, access: &Access, cx: &App) -> Result<()> {
        ensure!(
            self.build_access(cx).as_ref() == Some(access) && !self.settings_modified(),
            "{}",
            changed()
        );
        Ok(())
    }

    fn reload_model(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy() || self.settings_modified() {
            return;
        }
        let Some(access) = self.build_access(cx) else {
            return;
        };
        let reload = match self.project.read(cx).prepare_java_reload(access.tree, cx) {
            Ok(reload) => reload,
            Err(error) => {
                self.status = Some((error.to_string(), Color::Warning));
                cx.notify();
                return;
            }
        };
        let prompt = reload_prompt(
            ui::t("Reload Java project?"),
            &access.root,
            None,
            window,
            cx,
        );
        if let Some(state) = &mut self.structure {
            state.environment.busy = Some(Operation::Import);
        }
        self.status = None;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let outcome = async {
                if prompt.await? != 0 {
                    return Ok(false);
                }
                let request = this.update(cx, |this, cx| {
                    this.check_reload(&access, cx)?;
                    anyhow::Ok(
                        this.project
                            .update(cx, |project, cx| project.reload_java_model(reload, cx)),
                    )
                })??;
                request.await?;
                Ok(true)
            }
            .await;
            this.update(cx, |this, cx| this.finish_operation(&access, outcome, cx))
                .log_err();
        })
        .detach();
    }

    pub(super) fn locate_service(
        &mut self,
        role: Option<JdkRole>,
        target: Option<&ProjectPath>,
        cx: &mut Context<Self>,
    ) {
        let (Some(role), Some(target), Some(state)) = (role, target, &mut self.structure) else {
            return;
        };
        if state.tree != Some(target.worktree_id) {
            return;
        }
        state.section = Section::Tools;
        state.environment.repair = Some(role);
        self.reset_scroll();
        self.refresh_build_tools(cx);
        cx.notify();
    }

    pub(super) fn add_service_issues(&self, model: &mut Model, cx: &App) {
        let Some(tree) = self.structure.as_ref().and_then(|state| state.tree) else {
            return;
        };
        let project = self.project.read(cx);
        let services = project.java_servers(tree, cx);
        let has_java = !services.is_empty()
            || !model.modules.is_empty()
            || self.structure.as_ref().is_some_and(|s| s.index.has_java);
        if !has_java {
            return;
        }
        let mut issue = |role, message: &'static str| {
            if !model
                .sdk_issues
                .iter()
                .any(|(directory, _, _, key)| directory.is_none() && *key == role)
            {
                model
                    .sdk_issues
                    .push((None, message.to_owned(), Section::Tools, role));
            }
        };
        for service in services {
            if service.status == JavaServerStatus::Failed {
                issue(
                    service.role,
                    if service.role == JdkRole::Jdtls {
                        ui::t("JDT LS could not start.")
                    } else {
                        ui::t("Spring Tools could not start.")
                    },
                );
            }
        }
        if project
            .spring_project(tree)
            .is_some_and(|spring| matches!(spring.status, SpringStatus::Failed(_)))
        {
            issue(JdkRole::Spring, ui::t("Spring Tools could not start."));
        }
        if self
            .preview
            .as_ref()
            .is_some_and(|preview| preview.jdt_launcher.is_none())
        {
            issue(
                JdkRole::Jdtls,
                ui::t("A full JDK 25 is required to start JDT LS."),
            );
        }
        if project
            .java_projects_for_worktree(tree)
            .any(|(_, state)| matches!(state.status(), JavaImportStatus::Failed(_)))
        {
            issue(
                JdkRole::Jdtls,
                ui::t("Java import failed. Check the build tools and dependencies."),
            );
        }
    }

    pub(in crate::jdk_manager) fn binding_detail(
        &self,
        binding: Option<(&Scope, JdkRole)>,
    ) -> Option<(String, Color)> {
        let (scope, role) = binding?;
        let selection = resolve_jdk(
            &self.settings,
            &scope.root,
            scope.module.as_deref(),
            role,
            scope.run.as_deref(),
        );
        let source = match selection.origin.as_ref() {
            Some(JdkOrigin::UserDefault) => ui::t("Default JDK").to_owned(),
            Some(JdkOrigin::Project) if selection.inherited => ui::t("Project SDK").to_owned(),
            Some(JdkOrigin::ProjectCompiler) if selection.inherited => {
                ui::t("Java compiler").to_owned()
            }
            Some(JdkOrigin::Module(directory) | JdkOrigin::ModuleCompiler(directory))
                if selection.inherited =>
            {
                format!(
                    "{} · {}",
                    if matches!(selection.origin, Some(JdkOrigin::ModuleCompiler(_))) {
                        ui::t("Module compiler")
                    } else {
                        ui::t("Module SDK")
                    },
                    relative(&scope.root, directory)
                )
            }
            _ => String::new(),
        };
        let mut parts = Vec::new();
        if !source.is_empty() {
            parts.push(source);
        }
        let home = selection.home.as_ref().or_else(|| {
            self.preview
                .as_ref()
                .filter(|_| role == JdkRole::Jdtls)?
                .jdt_launcher
                .as_ref()
        });
        let jdk = home.and_then(|path| self.installation(path));
        if let Some(installation) = jdk {
            if role == JdkRole::Jdtls && selection.home.is_none() {
                parts.push(format!(
                    "{} · {}",
                    installation.version,
                    installation.home.display()
                ));
            }
            parts.push(source_name(installation.source).to_owned());
            if role == JdkRole::Module
                && let Some(actual) = self
                    .preview
                    .as_ref()
                    .and_then(|preview| preview.runtimes.get(&installation.major))
                && *actual != installation.home
            {
                return Some((
                    format!(
                        "{} · {}",
                        ui::t("JDT uses a different installation for this Java version"),
                        actual.display()
                    ),
                    Color::Warning,
                ));
            }
        }
        (!parts.is_empty()).then(|| (parts.join(" · "), Color::Muted))
    }

    pub(super) fn import_status(&self, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let Some(access) = self.build_access(cx) else {
            return div();
        };
        let services = self.project.read(cx).java_servers(access.tree, cx);
        let failed = services.iter().any(|service| {
            service.role == JdkRole::Jdtls && service.status == JavaServerStatus::Failed
        });
        let starting = services.iter().any(|service| {
            service.role == JdkRole::Jdtls && service.status == JavaServerStatus::Starting
        });
        let launcher_missing = self
            .preview
            .as_ref()
            .is_some_and(|preview| preview.jdt_launcher.is_none());
        if !launcher_missing
            && !starting
            && services
                .iter()
                .filter(|server| server.role == JdkRole::Jdtls)
                .count()
                < 2
            && let Some(control) = self.java_support_control(&access, window, cx)
        {
            return control;
        }
        let project = self.project.read(cx);
        let mut imports = project
            .java_projects_for_worktree(access.tree)
            .map(|(_, state)| state);
        let state = imports.next();
        let multiple = imports.next().is_some();
        let (label, color) = if failed {
            (ui::t("JDT LS could not start."), Color::Error)
        } else if starting {
            (ui::t("Starting JDT LS…"), Color::Muted)
        } else if multiple {
            (
                ui::t("Multiple Java services are active in this project."),
                Color::Warning,
            )
        } else {
            match state.map(|state| state.status()) {
                Some(JavaImportStatus::Ready) => (ui::t("Java model ready"), Color::Success),
                Some(JavaImportStatus::Loading) => (ui::t("Importing Java modules…"), Color::Muted),
                Some(JavaImportStatus::AwaitingBuildSync) => {
                    (ui::t("Waiting for build synchronization."), Color::Warning)
                }
                Some(JavaImportStatus::Restricted) => (ui::t("Restricted Mode"), Color::Warning),
                Some(JavaImportStatus::Failed(error))
                    if error.ends_with("timed out")
                        && state.is_some_and(|state| state.snapshot().is_some()) =>
                {
                    (
                        ui::t("Java import timed out. Showing the last successful model."),
                        Color::Warning,
                    )
                }
                Some(JavaImportStatus::Failed(_))
                    if state.is_some_and(|state| state.snapshot().is_some()) =>
                {
                    (
                        ui::t("Java import failed. Showing the last successful model."),
                        Color::Warning,
                    )
                }
                Some(JavaImportStatus::Failed(error))
                    if error == "Waiting for JDT project import" =>
                {
                    (
                        ui::t(
                            "No Java modules were imported. Check the build tools and dependencies.",
                        ),
                        Color::Warning,
                    )
                }
                Some(JavaImportStatus::Failed(error)) if error.ends_with("timed out") => (
                    ui::t("Java import timed out. Reload the project to retry."),
                    Color::Error,
                ),
                Some(JavaImportStatus::Failed(_)) => (
                    ui::t("Java import failed. Check the build tools and dependencies."),
                    Color::Error,
                ),
                None if launcher_missing => (
                    ui::t("A full JDK 25 is required to start JDT LS."),
                    Color::Error,
                ),
                None => (ui::t("Java model not loaded"), Color::Muted),
            }
        };
        let label: SharedString = if !multiple
            && !starting
            && !failed
            && let Some(state) = state
            && state.status() == &JavaImportStatus::Loading
            && let Some(progress) = state.import_progress()
        {
            import_message(progress).into()
        } else {
            label.into()
        };
        let check = failed || launcher_missing;
        let action = if check {
            ui::t("Check JDK")
        } else if state.is_none() {
            ui::t("Load Java project")
        } else {
            ui::t("Reload Java project")
        };
        v_flex()
            .w_full()
            .gap_1()
            .flex_none()
            .debug_selector(|| "java-import-status".into())
            .child(
                div()
                    .id("java-import-message")
                    .aria_label(label.clone())
                    .role(if color == Color::Error {
                        Role::Alert
                    } else {
                        Role::Status
                    })
                    .child(Label::new(label).color(color)),
            )
            .child(
                h_flex().flex_wrap().gap_2().child(
                    Button::new("java-reimport", action)
                        .tab_index(0isize)
                        .start_icon(
                            Icon::new(if check {
                                IconName::Settings
                            } else {
                                IconName::RotateCw
                            })
                            .size(IconSize::Small),
                        )
                        .disabled(
                            self.busy()
                                || !check
                                    && (starting
                                        || multiple
                                        || self.settings_modified()
                                        || state.is_some_and(|state| {
                                            state.status() == &JavaImportStatus::Loading
                                        })),
                        )
                        .on_click(cx.listener(move |this, _, window, cx| {
                            if this.java_owner(&access, cx).is_none() {
                                return;
                            }
                            if check {
                                if let Some(state) = &mut this.structure {
                                    state.environment.repair = Some(JdkRole::Jdtls);
                                    state.section = Section::Tools;
                                }
                                this.reset_scroll();
                                this.refresh_build_tools(cx);
                                cx.notify();
                            } else if this.project.read(cx).java_project(access.tree).is_none() {
                                this.restart_service(JdkRole::Jdtls, cx);
                            } else {
                                this.reload_model(window, cx);
                            }
                        })),
                ),
            )
    }

    fn spring_jar_control(
        &self,
        access: &Access,
        jar: Option<&Path>,
        restart: Option<Button>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let title = ui::t("Spring Tools JAR (user)");
        let path = jar
            .map(build_tools::installation_path)
            .unwrap_or_else(|| ui::t("Not configured").into());
        let (path, color) = if self.spring_draft().is_some() {
            (format!("{} · {path}", ui::t("Unsaved")), Color::Modified)
        } else {
            (path, Color::Default)
        };
        let choose = Button::new("choose-spring-jar", ui::t("Choose trusted JAR…"))
            .start_icon(Icon::new(IconName::FolderOpen).size(IconSize::Small))
            .tab_index(0isize)
            .aria_label(ui::t("Select Spring Tools JAR"))
            .aria_description(format!("{title} · {path}"))
            .disabled(self.busy())
            .on_click(cx.listener({
                let access = access.clone();
                move |this, _, _, cx| {
                    if this.build_access(cx).as_ref() == Some(&access) {
                        this.choose_spring_jar(cx);
                    }
                }
            }));
        let clear = Button::new("clear-spring-jar", ui::t("Clear binding"))
            .tab_index(0isize)
            .aria_label(format!("{} · {title}", ui::t("Clear binding")))
            .disabled(self.busy() || jar.is_none())
            .on_click(cx.listener({
                let access = access.clone();
                move |this, _, _, cx| {
                    if this.build_access(cx).as_ref() == Some(&access) {
                        this.clear_spring_jar(cx);
                    }
                }
            }));
        let row = v_flex()
            .debug_selector(|| "spring-tools-jar".into())
            .w_full()
            .gap_1()
            .child(build_tools::field(title, path, color))
            .child(
                h_flex()
                    .w_full()
                    .gap_1()
                    .flex_wrap()
                    .child(choose)
                    .child(clear)
                    .children(restart),
            );
        self.focus_row("spring-tools-jar", row, window, cx)
    }

    fn service_control(
        &self,
        scope: &Scope,
        role: JdkRole,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let mut content = v_flex()
            .gap_1()
            .w_full()
            .flex_none()
            .child(self.render_binding(Some((scope, role)), window, cx));
        let Some(access) = self.build_access(cx) else {
            return content;
        };
        if role == JdkRole::Jdtls
            && self
                .preview
                .as_ref()
                .is_some_and(|preview| preview.jdt_launcher.is_some())
            && let Some(control) = self.java_support_control(&access, window, cx)
        {
            return content.child(control);
        }
        let jar = if role == JdkRole::Spring {
            self.spring_jar(cx)
        } else {
            None
        };
        let project = self.project.read(cx);
        let mut active = false;
        let mut pending = false;
        let show_restart;
        if role == JdkRole::Spring
            && let Some(service) = project.spring_project(access.tree)
        {
            let status = &service.status;
            let (label, color) = match status {
                SpringStatus::Importing => (ui::t("Importing Java project…"), Color::Muted),
                SpringStatus::NoSpring => (ui::t("No Spring modules detected"), Color::Muted),
                SpringStatus::NotConfigured => (ui::t("Not configured"), Color::Muted),
                SpringStatus::Starting => (ui::t("Starting Spring Tools…"), Color::Muted),
                SpringStatus::Indexing => (ui::t("Indexing Spring beans…"), Color::Muted),
                SpringStatus::Ready => (ui::t("Running"), Color::Success),
                SpringStatus::Incomplete => (ui::t("Partial Spring index"), Color::Warning),
                SpringStatus::Failed(_) => (
                    ui::t(
                        "Spring Tools failed. Check the JAR or review the JDK in Project Structure.",
                    ),
                    Color::Error,
                ),
            };
            if !matches!(status, SpringStatus::NotConfigured) {
                content = content.child(
                    div()
                        .id("spring-tools-status")
                        .role(if color == Color::Error {
                            Role::Alert
                        } else {
                            Role::Status
                        })
                        .aria_label(label)
                        .child(detail(label, color)),
                );
            }
            show_restart = jar.is_some()
                && !matches!(status, SpringStatus::NoSpring | SpringStatus::Importing);
            active = !matches!(status, SpringStatus::NotConfigured);
            pending = matches!(status, SpringStatus::Starting);
        } else {
            for service in project
                .java_servers(access.tree, cx)
                .iter()
                .filter(|service| service.role == role)
            {
                active = true;
                let (label, color) = match &service.status {
                    JavaServerStatus::Starting => {
                        pending = true;
                        (ui::t("Starting…").to_owned(), Color::Muted)
                    }
                    JavaServerStatus::Failed => (
                        ui::t("Language service failed to start.").to_owned(),
                        Color::Error,
                    ),
                    JavaServerStatus::Running { java_home } => {
                        let label = java_home
                            .as_ref()
                            .map(|home| format!("{} · {}", ui::t("Running with"), home.display()))
                            .unwrap_or_else(|| ui::t("Running").to_owned());
                        (label, Color::Muted)
                    }
                };
                content = content.child(detail(label, color));
            }
            show_restart = role == JdkRole::Jdtls || active;
            if jar.is_some() && !active {
                content = content.child(detail(ui::t("Java model not loaded"), Color::Muted));
            }
        }
        let restart = show_restart.then(|| {
            let label = if self.settings_modified() {
                ui::t("Apply and restart")
            } else if active {
                ui::t("Restart service")
            } else {
                ui::t("Start service")
            };
            let missing = if role == JdkRole::Jdtls {
                self.preview
                    .as_ref()
                    .is_none_or(|preview| preview.jdt_launcher.is_none())
            } else {
                resolve_jdk(&self.settings, &scope.root, None, role, None)
                    .home
                    .as_ref()
                    .is_some_and(|home| {
                        self.scan.is_some()
                            || self
                                .installation(home)
                                .is_none_or(|jdk| compatibility_issue(jdk, role, None).is_some())
                    })
            };
            let access = access.clone();
            Button::new(
                if role == JdkRole::Jdtls {
                    "restart-jdtls"
                } else {
                    "restart-spring"
                },
                label,
            )
            .style(ButtonStyle::Outlined)
            .start_icon(
                Icon::new(if active {
                    IconName::RotateCw
                } else {
                    IconName::PlayOutlined
                })
                .size(IconSize::Small),
            )
            .tab_index(0isize)
            .disabled(self.busy() || pending || missing)
            .aria_label(format!("{label} · {}", role_name(role, false)))
            .on_click(cx.listener(move |this, _, _, cx| {
                if this.java_owner(&access, cx).is_some() {
                    this.restart_service(role, cx);
                }
            }))
        });
        if role == JdkRole::Spring {
            content.child(self.spring_jar_control(&access, jar.as_deref(), restart, window, cx))
        } else {
            content.child(self.focus_row("jdtls-actions", h_flex().children(restart), window, cx))
        }
    }

    pub(super) fn render_environment(
        &self,
        content: Div,
        scope: &Scope,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let repair = self
            .structure
            .as_ref()
            .and_then(|state| state.environment.repair);
        let services = |mut view: Div, window: &mut Window, cx: &mut Context<Self>| {
            view = view.child(heading(ui::t("Language services"), cx));
            let mut order = [JdkRole::Jdtls, JdkRole::Spring];
            if repair == Some(JdkRole::Spring) {
                order.reverse();
            }
            for role in order {
                view = view.child(self.service_control(scope, role, window, cx));
            }
            view
        };
        let builds = |mut view: Div, window: &mut Window, cx: &mut Context<Self>| {
            view = view.child(self.render_build_tools(&scope.root, window, cx));
            let mut order = [
                JdkRole::MavenImporter,
                JdkRole::MavenRunner,
                JdkRole::MavenToolchain,
                JdkRole::Gradle,
            ];
            let selected = self
                .structure
                .as_ref()
                .is_some_and(|state| state.tools.selected_gradle());
            let first = match repair {
                Some(
                    role @ (JdkRole::MavenImporter
                    | JdkRole::MavenRunner
                    | JdkRole::MavenToolchain
                    | JdkRole::Gradle),
                ) => role,
                _ if selected => JdkRole::Gradle,
                _ => JdkRole::MavenImporter,
            };
            order.sort_by_key(|role| *role != first);
            view = view.child(heading(ui::t("Build JVMs"), cx));
            for role in order {
                view = view.child(self.render_binding(Some((scope, role)), window, cx));
            }
            view
        };
        if matches!(repair, Some(JdkRole::Jdtls | JdkRole::Spring)) {
            let content = services(content, window, cx);
            builds(content, window, cx)
        } else {
            let content = builds(content, window, cx);
            services(content, window, cx)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fs::Fs as _;
    use gpui::TestAppContext;
    use language::{FakeLspAdapter, Language, LanguageConfig, LanguageMatcher};
    use serde_json::json;

    #[gpui::test]
    async fn spring_tools_jar_is_staged_and_merged_only_in_user_settings(cx: &mut TestAppContext) {
        let (project, fs) = crate::jdk_manager::tests::project(cx).await;
        let original = Path::new(util::path!("/installed/first.jar"));
        let replacement = Path::new(util::path!("/installed/second.jar"));
        let inside = Path::new(util::path!("/tools/other.jar"));
        let alias = Path::new(util::path!("/installed/alias.jar"));
        fs.insert_tree(
            util::path!("/installed"),
            json!({"first.jar":"", "second.jar":"", "bad.txt":"", "directory.jar":{}}),
        )
        .await;
        fs.insert_file(inside, Vec::new()).await;
        fs.insert_symlink(alias, inside.to_owned()).await;
        let mut user = json!({
            "gradle_installations": {(util::path!("/project")): util::path!("/installed/gradle")},
            "lsp": {
                "spring-boot": {"settings":{"server_jar":original, "keep":true}},
                "jdtls": {"settings":{"keep":1}}
            },
            "tab_size": 6
        });
        fs.insert_tree(
            paths::config_dir(),
            json!({"settings.json":user.to_string()}),
        )
        .await;
        cx.update_global::<SettingsStore, _>(|store, cx| {
            store
                .set_user_settings(&user.to_string(), cx)
                .result()
                .expect("user settings");
        });
        let target = project.read_with(cx, |project, cx| {
            project
                .find_project_path(Path::new(util::path!("/project")), cx)
                .expect("project")
        });
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project, window, cx));
        workspace.update_in(cx, |workspace, window, cx| {
            open_target(
                workspace,
                &OpenProjectStructure {
                    target: Some(target),
                    ..Default::default()
                },
                Some(JdkRole::Spring),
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
        let choose = |path: Option<&Path>, cx: &mut gpui::VisualTestContext| {
            handle
                .update(cx, |manager, _, cx| manager.choose_spring_jar(cx))
                .expect("choose");
            cx.simulate_path_prompt_response(|options| {
                assert!(options.files && !options.directories && !options.multiple);
                path.map(|path| vec![path.to_owned()])
            });
            cx.run_until_parked();
        };
        let mut controls = gpui::VisualTestContext::from_window(handle.into(), &cx.cx);
        handle
            .update(cx, |manager, window, cx| {
                assert_eq!(manager.spring_jar(cx).as_deref(), Some(original));
                window.activate_window();
                window.focus(&manager.focus_handle(cx), cx);
            })
            .expect("existing binding");
        controls.simulate_accessibility_activation();
        controls.simulate_resize(gpui::size(px(560.), px(375.)));
        for expected in [
            ui::t("Select Spring Tools JAR").to_string(),
            format!(
                "{} · {}",
                ui::t("Clear binding"),
                ui::t("Spring Tools JAR (user)")
            ),
        ] {
            let mut labels = Vec::new();
            for _ in 0..28 {
                controls.simulate_keystrokes("tab");
                controls.run_until_parked();
                let label = controls.update(|window, _| {
                    let tree: serde_json::Value = serde_json::from_str(
                        &window.debug_a11y_tree_json().expect("accessibility tree"),
                    )
                    .expect("accessibility JSON");
                    let focus = tree["gpui_focus"].as_str().unwrap_or_default();
                    tree["nodes"][focus]["aria"]["label"]
                        .as_str()
                        .unwrap_or_default()
                        .to_owned()
                });
                labels.push(label.clone());
                if label == expected {
                    break;
                }
            }
            assert_eq!(labels.last(), Some(&expected), "Tab order: {labels:?}");
            #[cfg(debug_assertions)]
            {
                let viewport = handle
                    .update(cx, |manager, _, _| manager.scroll.bounds())
                    .expect("viewport");
                let row = controls
                    .debug_bounds("spring-tools-jar")
                    .expect("Spring Tools JAR row");
                assert!(
                    row.top() >= viewport.top() && row.bottom() <= viewport.bottom(),
                    "Focused JAR control must be visible: {row:?} in {viewport:?}"
                );
            }
        }
        let keystroke = gpui::Keystroke::parse("enter").expect("enter");
        controls
            .cx
            .dispatch_keystroke(handle.into(), keystroke.clone());
        controls.simulate_event(gpui::KeyUpEvent { keystroke });
        controls.run_until_parked();
        handle
            .update(cx, |manager, _, cx| {
                assert!(manager.settings_modified() && manager.spring_jar(cx).is_none());
            })
            .expect("cleared by keyboard");
        choose(None, cx);
        handle
            .update(cx, |manager, _, cx| {
                assert!(manager.settings_modified() && manager.spring_jar(cx).is_none());
                manager.discard_changes(cx);
                assert!(!manager.settings_modified());
                assert_eq!(manager.spring_jar(cx).as_deref(), Some(original));
            })
            .expect("discard");
        choose(Some(replacement), cx);
        choose(Some(original), cx);
        handle
            .update(cx, |manager, _, _| assert!(!manager.settings_modified()))
            .expect("switching back to the original binding cancels the edit");
        choose(Some(replacement), cx);
        for invalid in [
            inside,
            alias,
            Path::new(util::path!("/installed/bad.txt")),
            Path::new(util::path!("/installed/directory.jar")),
            Path::new(util::path!("/installed/missing.jar")),
        ] {
            choose(Some(invalid), cx);
            handle
                .update(cx, |manager, _, cx| {
                    assert!(matches!(manager.status, Some((_, Color::Error))));
                    assert!(!manager.busy() && manager.settings_modified());
                    assert_eq!(manager.spring_jar(cx).as_deref(), Some(replacement));
                })
                .expect("invalid choice leaves the previous draft intact");
        }
        assert_eq!(
            fs.load(paths::settings_file()).await.expect("unmodified"),
            user.to_string()
        );
        fs.remove_file(replacement, Default::default())
            .await
            .expect("move installation");
        handle
            .update(cx, |manager, _, cx| manager.apply(cx))
            .expect("validate again on apply");
        cx.run_until_parked();
        handle
            .update(cx, |manager, _, cx| {
                assert!(manager.settings_modified() && !manager.busy());
                assert_eq!(manager.spring_jar(cx).as_deref(), Some(replacement));
                assert!(matches!(manager.status, Some((_, Color::Error))));
            })
            .expect("missing JAR retains draft");
        assert_eq!(
            fs.load(paths::settings_file()).await.expect("unmodified"),
            user.to_string()
        );
        fs.insert_file(replacement, Vec::new()).await;
        let mut concurrent = user.clone();
        concurrent["lsp"]["spring-boot"]["settings"]["server_jar"] =
            json!(util::path!("/installed/third.jar"));
        fs.insert_file(paths::settings_file(), concurrent.to_string().into_bytes())
            .await;
        handle
            .update(cx, |manager, _, cx| {
                manager.stage_gradle_home(PathBuf::from(util::path!("/project")), None, cx);
            })
            .expect("stage adjacent edit");
        cx.run_until_parked();
        handle
            .update(cx, |manager, _, cx| {
                assert_eq!(
                    manager.gradle_draft(Path::new(util::path!("/project"))),
                    Some(None)
                );
                manager.apply(cx);
            })
            .expect("save conflict");
        cx.run_until_parked();
        handle
            .update(cx, |manager, _, cx| {
                assert!(manager.settings_modified() && !manager.busy());
                assert!(matches!(manager.status, Some((_, Color::Error))));
                assert_eq!(manager.spring_jar(cx).as_deref(), Some(replacement));
            })
            .expect("conflict retains the replacement");
        assert_eq!(
            fs.load(paths::settings_file())
                .await
                .expect("conflicting settings"),
            concurrent.to_string()
        );
        user["lsp"]["spring-boot"]["settings"]["keep"] = json!("changed elsewhere");
        user["lsp"]["jdtls"]["settings"]["keep"] = json!(2);
        fs.insert_file(paths::settings_file(), user.to_string().into_bytes())
            .await;
        handle
            .update(cx, |manager, _, cx| manager.apply(cx))
            .expect("retry");
        cx.run_until_parked();
        user["lsp"]["spring-boot"]["settings"]["server_jar"] = json!(replacement);
        user.as_object_mut()
            .expect("settings")
            .remove("gradle_installations");
        let saved = fs.load(paths::settings_file()).await.expect("replacement");
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&saved).expect("settings"),
            user
        );
        handle
            .update(cx, |manager, _, cx| {
                assert!(!manager.settings_modified() && !manager.busy());
                assert_eq!(manager.spring_jar(cx).as_deref(), Some(replacement));
                manager.clear_spring_jar(cx);
                manager.apply(cx);
            })
            .expect("remove only the binding");
        cx.run_until_parked();
        user["lsp"]["spring-boot"]["settings"]
            .as_object_mut()
            .expect("settings")
            .remove("server_jar");
        let saved = fs.load(paths::settings_file()).await.expect("cleared");
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&saved).expect("settings"),
            user
        );
        handle
            .update(cx, |manager, _, cx| {
                assert!(!manager.settings_modified() && manager.spring_jar(cx).is_none());
            })
            .expect("no binding");
        choose(Some(original), cx);
        handle
            .update(cx, |manager, _, cx| {
                use project::trusted_worktrees::PathTrust;
                let access = manager.build_access(cx).expect("trusted project");
                let store = manager.project.read(cx).worktree_store();
                let paths = || collections::HashSet::from_iter([PathTrust::Worktree(access.tree)]);
                let trust = TrustedWorktrees::try_get_global(cx).expect("trust store");
                manager.apply(cx);
                trust.update(cx, |trust, cx| {
                    trust.restrict(store.downgrade(), paths(), cx);
                    trust.trust(&store, paths(), cx);
                });
            })
            .expect("replace trust grant during validation");
        cx.run_until_parked();
        handle
            .update(cx, |manager, _, cx| {
                assert!(manager.settings_modified() && !manager.busy());
                assert!(matches!(manager.status, Some((_, Color::Error))));
                assert_eq!(manager.spring_jar(cx).as_deref(), Some(original));
                manager.discard_changes(cx);
                assert!(manager.spring_jar(cx).is_none());
            })
            .expect("the previous grant cannot save a binding");
        assert_eq!(
            fs.load(paths::settings_file()).await.expect("unchanged"),
            saved
        );
    }

    #[gpui::test]
    async fn project_structure_trust_review_only_includes_the_selected_folder(
        cx: &mut TestAppContext,
    ) {
        cx.update(|cx| {
            let settings = SettingsStore::test(cx);
            cx.set_global(settings);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            editor::init(cx);
            menu::init();
            project::trusted_worktrees::init(Default::default(), cx);
        });
        let fs = fs::FakeFs::new(cx.executor());
        let first = Path::new(util::path!("/one/service"));
        let second = Path::new(util::path!("/two/service"));
        for directory in [first, second] {
            fs.insert_tree(directory, json!({"pom.xml":"<project/>"}))
                .await;
        }
        let project = Project::test_with_worktree_trust(fs, [first, second], cx).await;
        let (target, trees, trust) = project.read_with(cx, |project, cx| {
            (
                project
                    .find_project_path(second, cx)
                    .expect("selected project"),
                project.worktree_store(),
                TrustedWorktrees::try_get_global(cx).expect("trust manager"),
            )
        });
        let restricted = |cx: &gpui::VisualTestContext| {
            trust.read_with(cx, |trust, cx| {
                trust
                    .restricted_worktrees(&trees, cx)
                    .into_iter()
                    .map(|(_, root)| root.to_path_buf())
                    .collect::<BTreeSet<_>>()
            })
        };
        // The modal layer is rendered by MultiWorkspace. A standalone
        // workspace would accept focus but never dispatch the confirmation.
        let (multi, cx) = cx
            .add_window_view(|window, cx| workspace::MultiWorkspace::test_new(project, window, cx));
        let workspace = multi.read_with(cx, |multi, _| multi.workspace().clone());
        workspace.update_in(cx, |workspace, window, cx| {
            open_structure(
                workspace,
                &OpenProjectStructure {
                    target: Some(target),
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
            .update(cx, |manager, _, cx| manager.review_trust(cx))
            .expect("review folder");
        cx.run_until_parked();
        assert_eq!(
            restricted(cx),
            BTreeSet::from([first.to_owned(), second.to_owned()])
        );
        let prompt = workspace.read_with(cx, |workspace, cx| {
            workspace
                .active_modal::<workspace::security_modal::SecurityModal>(cx)
                .expect("trust dialog")
        });
        cx.update(|window, cx| {
            window.activate_window();
            window.focus(&prompt.focus_handle(cx), cx);
        });
        cx.run_until_parked();
        cx.update(|window, cx| {
            assert!(prompt.focus_handle(cx).is_focused(window));
            assert!(
                window
                    .context_stack()
                    .iter()
                    .any(|context| context.contains("SecurityModal"))
            );
        });
        cx.dispatch_action(menu::Confirm);
        cx.run_until_parked();
        assert_eq!(restricted(cx), BTreeSet::from([first.to_owned()]));
    }

    #[gpui::test]
    async fn apply_and_restart_waits_for_both_sdk_and_build_settings(cx: &mut TestAppContext) {
        cx.update(|cx| release_channel::init("0.0.0".parse().expect("test version"), cx));
        let (project, fs) = crate::jdk_manager::tests::project(cx).await;
        let root = Path::new(util::path!("/project"));
        fs.insert_file(root.join("settings.gradle"), Vec::new())
            .await;
        let original = json!({
            "gradle_installations": {
                (root.display().to_string()): util::path!("/first-gradle"),
                (util::path!("/tools")): util::path!("/other-gradle")
            },
            "tab_size": 6,
        });
        fs.insert_tree(
            paths::config_dir(),
            json!({"settings.json": original.to_string()}),
        )
        .await;
        cx.update_global::<SettingsStore, _>(|settings, cx| {
            settings
                .set_user_settings(&original.to_string(), cx)
                .result()
                .expect("user settings");
        });
        let (target, mut launches) = project.read_with(cx, |project, cx| {
            let languages = project.languages();
            languages.add(Arc::new(Language::new(
                LanguageConfig {
                    name: "Java".into(),
                    matcher: Arc::new(LanguageMatcher {
                        path_suffixes: vec!["java".into()],
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                None,
            )));
            let launches = languages.register_fake_lsp(
                "Java",
                FakeLspAdapter {
                    name: "jdtls",
                    ..Default::default()
                },
            );
            (project.find_project_path(root, cx).expect("root"), launches)
        });
        let tree = target.worktree_id;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));
        workspace.update_in(cx, |workspace, window, cx| {
            open_structure(
                workspace,
                &OpenProjectStructure {
                    target: Some(target),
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
        let jdk = std::env::temp_dir().join("jdk-25-for-launch");
        handle
            .update(cx, |manager, _, cx| {
                let scope = Scope {
                    root: root.to_owned(),
                    module: None,
                    run: None,
                };
                manager.assign(Some((scope, JdkRole::Jdtls)), Some(jdk.clone()), cx);
                manager.stage_gradle_home(root.to_owned(), None, cx);
            })
            .expect("stage changes");
        cx.run_until_parked();
        let mut changed = original.clone();
        changed["gradle_installations"][root.display().to_string()] =
            json!(util::path!("/third-gradle"));
        fs.insert_file(paths::settings_file(), changed.to_string().into_bytes())
            .await;
        handle
            .update(cx, |manager, _, cx| {
                assert_eq!(manager.gradle_draft(root), Some(None));
                manager.restart_service(JdkRole::Jdtls, cx);
            })
            .expect("first request");
        cx.run_until_parked();
        let current = fs
            .load(paths::settings_file())
            .await
            .expect("conflicting settings");
        assert!(current.contains("third-gradle") && !current.contains("jdk-25-for-launch"));
        assert!(launches.try_recv().is_err());
        fs.insert_file(paths::settings_file(), original.to_string().into_bytes())
            .await;
        handle
            .update(cx, |manager, _, cx| {
                assert!(manager.settings_modified() && !manager.busy());
                assert!(matches!(manager.status, Some((_, Color::Error))));
                manager.restart_service(JdkRole::Jdtls, cx);
            })
            .expect("retry");
        cx.run_until_parked();
        let current = fs
            .load(paths::settings_file())
            .await
            .expect("saved settings");
        assert!(
            !current.contains("first-gradle")
                && current.contains("other-gradle")
                && current.contains("tab_size")
        );
        assert!(current.contains("jdk-25-for-launch"));
        let _server = launches.try_recv().expect("a single acknowledged launch");
        assert!(launches.try_recv().is_err());
        handle
            .update(cx, |manager, _, cx| {
                assert!(!manager.settings_modified() && !manager.busy());
                assert_eq!(manager.gradle_draft(root), None);
                let selected = resolve_jdk(&jdk_settings(cx), root, None, JdkRole::Jdtls, None);
                assert_eq!(selected.home, Some(jdk));
                let services = project.read(cx).java_servers(tree, cx);
                assert_eq!(services.len(), 1);
                assert!(
                    services.iter().all(|service| {
                        matches!(service.status, JavaServerStatus::Running { .. })
                    })
                );
            })
            .expect("live service");
    }
}
