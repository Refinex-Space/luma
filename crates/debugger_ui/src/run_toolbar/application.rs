use super::*;
use crate::session::running::RunningState;
use project::debugger::java::{MainClass, PreparedJavaApplication, is_application};
use std::rc::Rc;
use tasks_ui::TaskSelection;
use workspace::tasks::TaskRestart;

impl Pin {
    pub(super) fn application(&self) -> Option<&DebugScenario> {
        match &self.identity {
            Identity::Debug(scenario, None) if self.file_based() && is_application(scenario) => {
                Some(scenario)
            }
            _ => None,
        }
    }
}

struct LaunchRequest {
    owner: WeakEntity<Workspace>,
    tree: WorktreeId,
    source: TaskSourceKind,
    selection: TaskSelection,
    from_editor: bool,
    pin: Option<Pin>,
    expected: Option<MainClass>,
}

struct JavaRestart {
    tree: WorktreeId,
    grant: WorktreeTrustVersion,
    entry: MainClass,
    configured: Option<(TaskSourceKind, String)>,
}

impl JavaRestart {
    fn resolve(&self, workspace: &Workspace, cx: &mut App) -> Option<JavaTarget> {
        if access(workspace, self.tree, cx)? != self.grant {
            return None;
        }
        let project = workspace.project().read(cx);
        let Some((source, fingerprint)) = &self.configured else {
            let snapshot = project.java_project(self.tree)?.snapshot()?;
            return Some(JavaTarget::Main(
                self.entry.application(snapshot).log_err()?,
            ));
        };
        let inventory = inventory(workspace, cx)?;
        let inventory = inventory.read(cx);
        let mut matching = inventory
            .worktree_scenarios_from_settings(self.tree)
            .chain(inventory.global_debug_scenarios_from_settings())
            .filter(|(kind, scenario)| {
                kind == source
                    && is_application(scenario)
                    && task::configuration_fingerprint(scenario)
                        .is_ok_and(|hash| &hash == fingerprint)
            });
        let (source, scenario) = matching.next()?;
        if matching.next().is_some() {
            return None;
        }
        let pin = Pin {
            tree: self.tree,
            source,
            root: project.worktree_for_id(self.tree, cx)?.read(cx).abs_path(),
            title: scenario.label.clone(),
            identity: Identity::Debug(Arc::new(scenario), None),
        };
        pin.available(workspace, cx)
            .then_some(JavaTarget::Saved(pin))
    }
}

impl LaunchRequest {
    fn restart(
        &self,
        application: &PreparedJavaApplication,
        workspace: &Workspace,
        cx: &mut App,
    ) -> Result<TaskRestart> {
        let changed = ui::t("Task configuration or workspace access changed");
        // A terminal may outlive the originating editor. Keep only the source
        // identity and a digest of the unexpanded configuration in its history.
        let configured = if let Some(pin) = &self.pin {
            Some((
                pin.source.clone(),
                task::configuration_fingerprint(pin.application().context(changed)?)?,
            ))
        } else {
            None
        };
        let restart = Rc::new(JavaRestart {
            tree: self.tree,
            grant: access(workspace, self.tree, cx).context(changed)?,
            entry: application.main_class(),
            configured,
        });
        let owner = self.owner.clone();
        let uses_editor = self.pin.is_some() && self.from_editor;
        Ok(TaskRestart::new(
            restart.configured.clone(),
            Rc::new(move |workspace, window, cx| {
                let owner = owner.clone();
                let restart = restart.clone();
                let selection = uses_editor.then(|| TaskSelection::capture(workspace, cx));
                window.defer(cx, move |window, cx| {
                    let Some(handle) = owner.upgrade() else {
                        return;
                    };
                    let target = handle.update(cx, |workspace, cx| {
                        if !current_workspace(workspace, &owner, cx)
                            || workspace.persistence_suspended()
                            || workspace.has_active_modal(window, cx)
                        {
                            return None;
                        }
                        if let Some(selection) = selection {
                            let (source, _) = restart.configured.as_ref()?;
                            if !selection.current(
                                workspace,
                                workspace.project().read(cx),
                                Some(restart.tree),
                                source,
                                true,
                                cx,
                            ) {
                                return None;
                            }
                        }
                        let bar = toolbar(workspace)?;
                        if bar.read(cx).pending.is_some() {
                            return None;
                        }
                        Some((bar, restart.resolve(workspace, cx)?))
                    });
                    if let Some((bar, target)) = target {
                        bar.update(cx, |bar, cx| {
                            bar.launch_java(
                                restart.tree,
                                target,
                                NewProcessMode::Task,
                                Some(restart.entry.clone()),
                                window,
                                cx,
                            )
                        });
                    } else {
                        handle.update(cx, RunToolbar::unavailable);
                    }
                });
            }),
        ))
    }

    fn check(&self, workspace: &Workspace, window: &mut Window, cx: &mut App) -> Result<()> {
        ensure!(
            current_workspace(workspace, &self.owner, cx)
                && !workspace.has_active_modal(window, cx)
                && self.selection.current(
                    workspace,
                    workspace.project().read(cx),
                    Some(self.tree),
                    &self.source,
                    self.from_editor,
                    cx,
                )
                && self
                    .pin
                    .as_ref()
                    .is_none_or(|pin| pin.available(workspace, cx)),
            "{}",
            ui::t("Task configuration or workspace access changed")
        );
        Ok(())
    }

    async fn start(
        self,
        scenario: Task<Result<Option<DebugScenario>>>,
        contexts: Option<Task<TaskContexts>>,
        mode: NewProcessMode,
        cx: &mut gpui::AsyncWindowContext,
    ) -> Result<()> {
        let Some(mut scenario) = scenario.await? else {
            return self.owner.update_in(cx, |workspace, window, cx| {
                self.check(workspace, window, cx)?;
                crate::java::show_main_classes(workspace, window, cx);
                Ok(())
            })?;
        };
        let context = if let Some(contexts) = contexts {
            let contexts = contexts.await;
            if self.from_editor {
                ensure!(
                    contexts.worktree() == Some(self.tree) && contexts.location().is_some(),
                    "{}",
                    ui::t("Task configuration or workspace access changed")
                );
                contexts.active_context()
            } else {
                contexts.task_context_for_worktree_id(self.tree)
            }
            .context(ui::t("Task configuration or workspace access changed"))?
            .clone()
        } else {
            task::TaskContext::default()
        };
        let preparation = self.owner.update_in(cx, |workspace, window, cx| {
            self.check(workspace, window, cx)?;
            let service = match self.pin.as_ref().map(|pin| &pin.source) {
                Some(TaskSourceKind::Worktree {
                    directory_in_worktree,
                    ..
                }) if !self.from_editor
                    && directory_in_worktree.as_unix_str()
                        == paths::local_settings_folder_name() =>
                {
                    BootWorkspace::application(workspace, self.tree, &scenario, cx)
                }
                None if self.from_editor => crate::java::editor_target(workspace, cx)
                    .filter(|(tree, _, test)| *tree == self.tree && !test)
                    .and_then(|(tree, path, _)| BootWorkspace::source(workspace, tree, &path, cx))
                    .filter(|target| {
                        scenario.config["mainClass"] == target.key.main
                            && scenario.config["projectName"] == target.key.module
                    }),
                _ => None,
            };
            if self.expected.is_none()
                && let Some(target) = service
            {
                ensure!(
                    BootWorkspace::launch_target(workspace, &target, mode, window, cx),
                    "{}",
                    ui::t("The Spring Boot launch changed. Check the service and try again.")
                );
                return anyhow::Ok(None);
            }
            if mode == NewProcessMode::Debug {
                let panel = workspace
                    .panel::<DebugPanel>(cx)
                    .context(ui::t("Java debugger is unavailable"))?;
                let active_buffer = workspace
                    .active_item_as::<editor::Editor>(cx)
                    .filter(|_| self.from_editor)
                    .and_then(|editor| editor.read(cx).active_buffer(cx))
                    .map(|buffer| buffer.downgrade());
                panel.update(cx, |panel, cx| {
                    panel.start_selected_session(
                        scenario,
                        project::DebugScenarioContext {
                            task_context: context.into(),
                            active_buffer,
                            worktree_id: Some(self.tree),
                        },
                        Some((self.selection.clone(), self.source.clone())),
                        window,
                        cx,
                    );
                });
                return anyhow::Ok(None);
            }
            if self.pin.is_some() {
                RunningState::substitute_variables_in_config(&mut scenario.config, &context);
            }
            Ok(Some(workspace.project().update(cx, |project, cx| {
                project.prepare_java_application(self.tree, scenario, cx)
            })))
        })??;
        let Some(preparation) = preparation else {
            return Ok(());
        };
        let application = preparation.await?;
        let launched = self.owner.update_in(cx, |workspace, window, cx| {
            self.check(workspace, window, cx)?;
            ensure!(
                self.expected.as_ref().is_none_or(|expected| expected == &application.main_class()),
                "{}", ui::t("The Java application changed. Check its module, save your changes and run again.")
            );
            let origin = if self.from_editor {
                Some((
                    self.selection
                        .document()
                        .context(ui::t("Task configuration or workspace access changed"))?,
                    self.source.clone(),
                ))
            } else {
                None
            };
            let restart = self.restart(&application, workspace, cx)?;
            anyhow::Ok(workspace.run_java_application(application, origin, restart, window, cx))
        })??;
        // Once transferred to the Run tool window the session must outlive
        // this selection and even a different editor becoming active.
        cx.spawn(async move |cx| {
            if let Err(error) = launched.await {
                self.owner
                    .update(cx, |workspace, cx| report(workspace, error, cx))
                    .log_err();
            }
        })
        .detach();
        Ok(())
    }
}

fn report(workspace: &mut Workspace, error: anyhow::Error, cx: &mut Context<Workspace>) {
    workspace.show_toast(
        Toast::new(
            NotificationId::unique::<LaunchRequest>(),
            ui::t(&error.to_string()).to_owned(),
        ),
        cx,
    );
}

pub(crate) fn toolbar(workspace: &Workspace) -> Option<Entity<RunToolbar>> {
    workspace
        .debugger_provider()?
        .run_toolbar()?
        .downcast()
        .ok()
}

impl RunToolbar {
    pub(crate) fn selected_application(&self) -> Option<(WorktreeId, DebugScenario)> {
        let pin = self.selected.as_ref()?;
        if !matches!(&pin.source, TaskSourceKind::Worktree { directory_in_worktree, .. }
            if directory_in_worktree.as_unix_str() == paths::local_settings_folder_name())
        {
            return None;
        }
        Some((pin.tree, pin.application()?.clone()))
    }

    pub(crate) fn select_application(
        &mut self,
        workspace: &Workspace,
        tree: WorktreeId,
        application: &DebugScenario,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.pending.is_some()
            || workspace.persistence_suspended()
            || !current_workspace(workspace, &self.workspace, cx)
            || access(workspace, tree, cx).is_none()
        {
            return false;
        }
        let Some(root) = workspace.project().read(cx).worktree_for_id(tree, cx) else {
            return false;
        };
        let Some(inventory) = inventory(workspace, cx) else {
            return false;
        };
        let Some((source, definition)) = inventory
            .read(cx)
            .worktree_scenarios_from_settings(tree)
            .find(|(source, definition)| {
                matches!(source, TaskSourceKind::Worktree { directory_in_worktree, .. }
                    if directory_in_worktree.as_unix_str() == paths::local_settings_folder_name())
                    && definition == application
            })
        else {
            return false;
        };
        let pin = Pin {
            tree,
            source,
            root: root.read(cx).abs_path(),
            title: definition.label.clone(),
            identity: Identity::Debug(Arc::new(definition), None),
        };
        if !pin.available(workspace, cx) {
            return false;
        }
        self.select(workspace, Some(pin), cx);
        true
    }

    pub(crate) fn run_main(
        &mut self,
        tree: WorktreeId,
        scenario: DebugScenario,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.start_java(
            tree,
            JavaTarget::Main(scenario),
            NewProcessMode::Task,
            window,
            cx,
        );
    }

    pub(crate) fn launch_file(
        &mut self,
        workspace: &Workspace,
        mode: NewProcessMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some((tree, path, false)) = crate::java::editor_target(workspace, cx) else {
            return false;
        };
        cx.defer_in(window, move |bar, window, cx| {
            bar.start_java(tree, JavaTarget::File(path), mode, window, cx);
        });
        true
    }

    pub(super) fn current_java(
        &mut self,
        workspace: &Entity<Workspace>,
        mode: NewProcessMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some((tree, path, test)) = crate::java::editor_target(workspace.read(cx), cx) else {
            return false;
        };
        if test {
            workspace.update(cx, |workspace, cx| {
                crate::java::show_test_context(workspace, mode, window, cx)
            });
        } else {
            self.start_java(tree, JavaTarget::File(path), mode, window, cx);
        }
        true
    }

    pub(super) fn start_java(
        &mut self,
        tree: WorktreeId,
        target: JavaTarget,
        mode: NewProcessMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.launch_java(tree, target, mode, None, window, cx);
    }

    fn launch_java(
        &mut self,
        tree: WorktreeId,
        target: JavaTarget,
        mode: NewProcessMode,
        expected: Option<MainClass>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.pending.is_some() {
            return;
        }
        let owner = self.workspace.clone();
        let Ok(Some((request, scenario, contexts))) = owner.update(cx, |workspace, cx| {
            if !current_workspace(workspace, &owner, cx)
                || workspace.persistence_suspended()
                || access(workspace, tree, cx).is_none()
            {
                Self::unavailable(workspace, cx);
                return None;
            }
            let mut request = LaunchRequest {
                owner: owner.clone(),
                tree,
                source: TaskSourceKind::UserInput,
                selection: TaskSelection::capture(workspace, cx),
                from_editor: false,
                pin: None,
                expected,
            };
            let mut contexts = None;
            let scenario = match target {
                JavaTarget::Saved(pin) => {
                    let Some(scenario) = pin
                        .application()
                        .cloned()
                        .filter(|_| pin.tree == tree && pin.available(workspace, cx))
                    else {
                        Self::unavailable(workspace, cx);
                        return None;
                    };
                    request.from_editor = DebugLaunch::uses_editor(&scenario);
                    request.source = pin.source.clone();
                    request.pin = Some(pin);
                    contexts = Some(tasks_ui::task_contexts(workspace, window, cx));
                    Task::ready(Ok(Some(scenario)))
                }
                JavaTarget::File(path) => {
                    if crate::java::editor_target(workspace, cx)
                        != Some((tree, path.clone(), false))
                    {
                        Self::unavailable(workspace, cx);
                        return None;
                    }
                    request.from_editor = true;
                    workspace
                        .project()
                        .update(cx, |project, cx| project.java_main_in_file(tree, path, cx))
                }
                JavaTarget::Main(scenario) => Task::ready(Ok(Some(scenario))),
            };
            Some((request, scenario, contexts))
        }) else {
            return;
        };
        self.generation = self.generation.wrapping_add(1);
        let generation = self.generation;
        self.preparing_java = true;
        self.pending = Some(cx.spawn_in(window, async move |bar, cx| {
            let result = request.start(scenario, contexts, mode, cx).await;
            bar.update(cx, |bar, cx| {
                if bar.generation == generation {
                    bar.pending = None;
                    bar.preparing_java = false;
                    cx.notify();
                    if let Err(error) = result {
                        owner
                            .update(cx, |workspace, cx| report(workspace, error, cx))
                            .log_err();
                    }
                }
            })
            .log_err();
        }));
        cx.notify();
    }

    pub(super) fn cancel_java(&mut self, generation: u64, cx: &mut Context<Self>) {
        if self.preparing_java && self.generation == generation {
            self.generation = self.generation.wrapping_add(1);
            self.pending = None;
            self.preparing_java = false;
            cx.notify();
        }
    }
}

pub(super) enum JavaTarget {
    Saved(Pin),
    File(PathBuf),
    Main(DebugScenario),
}
