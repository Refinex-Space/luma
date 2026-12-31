use super::*;
use gpui::Action;
use project::{WorktreeId, spring::SpringStatus};
use workspace::dock::{DockPosition, Panel, PanelActivity, PanelEvent, PanelStatus};

pub(crate) fn register(
    workspace: &mut Workspace,
    window: Option<&mut Window>,
    cx: &mut Context<Workspace>,
) {
    workspace.register_action(
        |workspace, action: &editor::actions::RevealBootService, window, cx| {
            let panel = install(workspace, window, cx);
            if !BootWorkspace::available(workspace, &action.target, cx) {
                return;
            }
            workspace.focus_panel::<BootWorkspace>(window, cx);
            panel.update(cx, |panel, cx| {
                let apps = panel.dashboard.read(cx).apps(cx);
                panel.select(&action.target.key, &apps);
                panel.pin(cx);
                panel.focus.focus(window, cx);
                cx.notify();
            });
        },
    );
    workspace.register_action(|workspace, _: &ShowBootDashboard, window, cx| {
        if !workspace.project().read(cx).is_local() {
            return;
        }
        let context = crate::java::editor_target(workspace, cx)
            .and_then(|(tree, path, test)| (!test).then_some((tree, path)));
        let panel = install(workspace, window, cx);
        let focused = panel.focus_handle(cx).contains_focused(window, cx);
        workspace.toggle_panel_focus::<BootWorkspace>(window, cx);
        if !focused {
            panel.update(cx, |panel, cx| {
                panel.follow_source(context, cx);
                cx.notify();
            });
        }
    });
    if let Some(window) = window {
        let project = workspace.project().clone();
        cx.observe_in(&project, window, |workspace, project, window, cx| {
            if workspace.panel::<BootWorkspace>(cx).is_none() && has_boot(project.read(cx), cx) {
                install(workspace, window, cx);
            }
        })
        .detach();
        if has_boot(project.read(cx), cx) {
            // During workspace construction not all docks have been attached.
            cx.defer_in(window, |workspace, window, cx| {
                install(workspace, window, cx);
            });
        }
    }
}

fn has_boot(project: &Project, cx: &App) -> bool {
    project.is_local()
        && !project.is_shared()
        && project.visible_worktrees(cx).any(|tree| {
            project
                .spring_project(tree.read(cx).id())
                .is_some_and(|slot| slot.modules.values().any(|module| module.boot))
        })
}

pub(super) fn install(
    workspace: &mut Workspace,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) -> Entity<BootWorkspace> {
    if let Some(panel) = workspace.panel::<BootWorkspace>(cx) {
        return panel;
    }
    let owner = cx.weak_entity();
    let project = workspace.project().clone();
    let dashboard = project.update(cx, |project, cx| project.spring_dashboard(cx));
    let panel = cx.new(|cx| BootWorkspace::new(owner, project, dashboard, cx));
    workspace.add_panel(panel.clone(), window, cx);
    panel
}

impl BootWorkspace {
    pub(super) fn follow_source(&mut self, source: Option<(WorktreeId, PathBuf)>, cx: &App) {
        let Some((tree, path)) = source else { return };
        let dashboard = self.dashboard.read(cx);
        if let Some(app) = dashboard.for_source(tree, &path, cx) {
            let apps = dashboard.apps(cx);
            if !self.selected.as_ref().is_some_and(|selected| {
                apps.iter().any(|current| {
                    current.key == *selected && current.source == path && current.key.tree == tree
                })
            }) {
                self.select(&app.key, &apps);
            }
        } else if self
            .project
            .read(cx)
            .spring_project(tree)
            .is_some_and(|slot| {
                matches!(
                    slot.status,
                    SpringStatus::Importing | SpringStatus::Starting | SpringStatus::Indexing
                )
            })
        {
            self.follow = Some((tree, path));
        }
    }

    pub(super) fn unavailable(&self, window: &Window, cx: &Context<Self>) -> impl IntoElement {
        let project = self.project.read(cx);
        let loading = self.dashboard.read(cx).loading()
            || self
                .selected
                .as_ref()
                .and_then(|key| self.targets.get(key))
                .is_some_and(|target| self.dashboard.read(cx).refreshing(target, cx));
        let missing = project.visible_worktrees(cx).any(|tree| {
            project
                .spring_project(tree.read(cx).id())
                .is_some_and(|slot| {
                    matches!(
                        slot.status,
                        SpringStatus::NotConfigured | SpringStatus::Failed(_)
                    )
                })
        });
        let label = if loading {
            ui::t("Waiting for Spring Tools…")
        } else if missing {
            ui::t("Java applications can run while Spring Tools is unavailable.")
        } else {
            ui::t("No Spring Boot applications found")
        };
        let small = window.viewport_size().width < px(640.);
        let action = |id: &'static str, label: &'static str, icon, action: Box<dyn Action>| {
            Button::new(id, label)
                .tab_index(0_isize)
                .label_size(if small {
                    LabelSize::Small
                } else {
                    LabelSize::Default
                })
                .start_icon(Icon::new(icon).size(IconSize::Small))
                .on_click(move |_, window, cx| window.dispatch_action(action.boxed_clone(), cx))
        };
        empty_state(IconName::Server, label).child(
            h_flex()
                .flex_wrap()
                .justify_center()
                .gap_1()
                .when(missing, |bar| {
                    bar.child(action(
                        "boot-add-tools",
                        ui::t("Select Spring Tools JAR"),
                        IconName::Folder,
                        Box::new(editor::actions::SelectSpringLanguageServer),
                    ))
                })
                .child(action(
                    "boot-java-app",
                    ui::t("Java Application…"),
                    IconName::PlayFilled,
                    Box::new(crate::java::EditApplication),
                ))
                .child(action(
                    "boot-structure",
                    ui::t("Project Structure…"),
                    IconName::Settings,
                    Box::new(workspace::OpenProjectStructure::default()),
                ))
                .child(
                    Button::new("boot-discover", ui::t("Refresh"))
                        .start_icon(Icon::new(IconName::RotateCw).size(IconSize::Small))
                        .tab_index(0_isize)
                        .disabled(loading)
                        .on_click(cx.listener(|this, _, _, cx| this.refresh(cx))),
                ),
        )
    }
}

impl EventEmitter<PanelEvent> for BootWorkspace {}

impl Panel for BootWorkspace {
    fn persistent_name() -> &'static str {
        "ServicesPanel"
    }
    fn panel_key() -> &'static str {
        Self::persistent_name()
    }
    fn position(&self, _: &Window, _: &App) -> DockPosition {
        DockPosition::Bottom
    }
    fn position_is_valid(&self, position: DockPosition) -> bool {
        position == DockPosition::Bottom
    }
    fn set_position(&mut self, _: DockPosition, _: &mut Window, _: &mut Context<Self>) {}
    fn default_size(&self, window: &Window, _: &App) -> Pixels {
        let ratio = if window.viewport_size().width < px(800.) {
            0.64
        } else {
            0.48
        };
        (window.viewport_size().height * ratio).clamp(px(245.), px(485.))
    }
    fn activation_priority(&self) -> u32 {
        12
    }
    fn icon(&self, _: &Window, _: &App) -> Option<IconName> {
        Some(IconName::Server)
    }
    fn icon_tooltip(&self, _: &Window, _: &App) -> Option<&'static str> {
        Some(ui::t("Services"))
    }
    fn toggle_action(&self) -> Box<dyn Action> {
        Box::new(ShowBootDashboard)
    }
    fn is_zoomed(&self, _: &Window, _: &App) -> bool {
        self.zoomed
    }
    fn set_zoomed(&mut self, zoomed: bool, _: &mut Window, cx: &mut Context<Self>) {
        self.zoomed = zoomed;
        cx.notify();
    }
    fn button_status(&self, cx: &App) -> PanelStatus {
        PanelStatus {
            activity: self
                .dashboard
                .read(cx)
                .activity()
                .map_or(PanelActivity::Idle, |state| match state {
                    BootState::Running | BootState::Starting | BootState::Stopping => {
                        PanelActivity::Running
                    }
                    BootState::Exited(0) => PanelActivity::Completed,
                    BootState::Stopped => PanelActivity::Stopped,
                    BootState::Failed | BootState::Exited(_) => PanelActivity::Failed,
                }),
            ..Default::default()
        }
    }
}

impl BootWorkspace {
    pub(crate) fn choices(workspace: &Workspace, tree: WorktreeId, cx: &App) -> Vec<BootTarget> {
        let Some(panel) = workspace.panel::<Self>(cx) else {
            return Vec::new();
        };
        let panel = panel.read(cx);
        let dashboard = panel.dashboard.read(cx);
        if dashboard.loading() {
            return Vec::new();
        }
        panel
            .targets
            .values()
            .filter(|target| {
                target.key.tree == tree
                    && target.application_name().is_none()
                    && !dashboard.refreshing(target, cx)
            })
            .cloned()
            .collect()
    }

    pub(crate) fn available(workspace: &Workspace, target: &BootTarget, cx: &App) -> bool {
        workspace
            .panel::<Self>(cx)
            .is_some_and(|panel| panel.read(cx).dashboard.read(cx).is_current(target, cx))
    }

    pub(crate) fn launch_target(
        workspace: &mut Workspace,
        target: &BootTarget,
        mode: crate::NewProcessMode,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) -> bool {
        if workspace.persistence_suspended() || !Self::available(workspace, target, cx) {
            return false;
        }
        let Some(panel) = workspace.focus_panel::<Self>(window, cx) else {
            return false;
        };
        panel.update(cx, |panel, cx| {
            let apps = panel.dashboard.read(cx).apps(cx);
            let Some(app) = apps.iter().find(|app| app.key == target.key) else {
                return false;
            };
            panel.select(&app.key, &apps);
            if app.state.active() {
                panel.switch(Page::Logs, window, cx);
            } else if panel.busy(app, cx) || panel.targets.get(&app.key) != Some(target) {
                return false;
            } else {
                let command = if mode == crate::NewProcessMode::Debug {
                    Command::Debug
                } else {
                    Command::Run
                };
                panel.perform(command, window, cx);
            }
            cx.notify();
            true
        })
    }

    pub(crate) fn application(
        workspace: &Workspace,
        tree: WorktreeId,
        application: &task::DebugScenario,
        cx: &App,
    ) -> Option<BootTarget> {
        let panel = workspace.panel::<Self>(cx)?;
        let dashboard = panel.read(cx).dashboard.read(cx);
        let app = dashboard.for_application(tree, application, cx)?;
        dashboard.target(&app, cx)
    }

    pub(crate) fn source(
        workspace: &Workspace,
        tree: WorktreeId,
        path: &std::path::Path,
        cx: &App,
    ) -> Option<BootTarget> {
        let panel = workspace.panel::<Self>(cx)?;
        let dashboard = panel.read(cx).dashboard.read(cx);
        let app = dashboard.for_source(tree, path, cx)?;
        dashboard.target(&app, cx)
    }

    pub(super) fn pin(&self, cx: &mut Context<Self>) {
        let Some(target) = self
            .selected
            .as_ref()
            .and_then(|key| self.targets.get(key))
            .cloned()
        else {
            return;
        };
        let owner = self.workspace.clone();
        let panel = cx.weak_entity();
        cx.defer(move |cx| {
            if !panel.upgrade().is_some_and(|panel| {
                let panel = panel.read(cx);
                panel.selected.as_ref() == Some(&target.key)
                    && panel.targets.get(&target.key) == Some(&target)
            }) {
                return;
            }
            owner
                .update(cx, |workspace, cx| {
                    let Some(toolbar) = crate::run_toolbar::toolbar(workspace) else {
                        return;
                    };
                    if Self::available(workspace, &target, cx) {
                        toolbar.update(cx, |bar, cx| bar.select_service(workspace, target, cx));
                    }
                })
                .log_err();
        });
    }

    pub(super) fn sync_toolbar(&self, cx: &mut Context<Self>) {
        let owner = self.workspace.clone();
        cx.defer(move |cx| {
            if let Some(owner) = owner.upgrade()
                && let Some(toolbar) = crate::run_toolbar::toolbar(owner.read(cx))
            {
                toolbar.update(cx, |bar, cx| bar.services_changed(cx));
            }
        });
    }
}

#[derive(Clone)]
pub(crate) struct ServiceExecution {
    panel: WeakEntity<BootWorkspace>,
    pub(crate) target: BootTarget,
    pub(crate) generation: u64,
    pub(crate) state: BootState,
}

impl ServiceExecution {
    pub(crate) fn perform(&self, restart: bool, window: &mut Window, cx: &mut App) {
        self.panel
            .update(cx, |panel, cx| {
                let Some(workspace) = panel.workspace.upgrade() else {
                    return;
                };
                if !crate::run_toolbar::current_workspace(workspace.read(cx), &panel.workspace, cx)
                    || workspace.read(cx).persistence_suspended()
                    || panel.targets.get(&self.target.key) != Some(&self.target)
                {
                    return;
                }
                let command = if restart {
                    Command::Restart
                } else {
                    Command::Stop
                };
                panel.perform_for(
                    &(self.target.key.clone(), self.generation),
                    command,
                    window,
                    cx,
                );
            })
            .log_err();
    }
}

impl BootWorkspace {
    pub(crate) fn execution(workspace: &Workspace, cx: &App) -> Option<ServiceExecution> {
        let panel = workspace.panel::<Self>(cx)?;
        let service = panel.read(cx);
        let key = service.selected.as_ref()?;
        let dashboard = service.dashboard.read(cx);
        let active = dashboard.active_run(key)?;
        if active.debug {
            return None;
        }
        Some(ServiceExecution {
            panel: panel.downgrade(),
            target: service.targets.get(key)?.clone(),
            generation: active.generation,
            state: active.state.clone(),
        })
    }

    pub(crate) fn restart_session(
        owner: &WeakEntity<Workspace>,
        session: &Entity<project::debugger::session::Session>,
        window: &mut Window,
        cx: &mut App,
    ) -> bool {
        let Some(workspace) = owner.upgrade() else {
            return false;
        };
        if !crate::run_toolbar::current_workspace(workspace.read(cx), owner, cx)
            || workspace.read(cx).persistence_suspended()
        {
            return false;
        }
        let Some(panel) = workspace.read(cx).panel::<Self>(cx) else {
            return false;
        };
        panel.update(cx, |panel, cx| {
            let dashboard = panel.dashboard.read(cx);
            let Some(run) = dashboard.debug_run(session) else {
                return false;
            };
            let key = run.key.clone();
            let generation = run.generation;
            let apps = dashboard.apps(cx);
            panel.select(&key, &apps);
            panel.perform_for(&(key, generation), Command::Restart, window, cx);
            true
        })
    }
}

impl BootWorkspace {
    pub(super) fn choose_target(
        &mut self,
        target: &BootTarget,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.targets.get(&target.key) != Some(target) {
            return;
        }
        let dashboard = self.dashboard.read(cx);
        let apps = dashboard.apps(cx);
        let Some(current) = apps.iter().find(|app| app.key == target.key) else {
            return;
        };
        if dashboard.target(current, cx).as_ref() != Some(target) {
            return;
        }
        self.select(&target.key, &apps);
        self.pin(cx);
        self.focus.focus(window, cx);
        cx.notify();
    }

    pub(super) fn compact_services(
        &self,
        apps: &[BootApp],
        selected: &BootApp,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let menu = ContextMenu::build(window, cx, |mut menu, _, _| {
            for app in apps {
                let key = app.key.clone();
                let Some(target) = self.targets.get(&key).cloned() else {
                    continue;
                };
                let owner = self.workspace.clone();
                let label = format!(
                    "{} · {} · {} · {}",
                    app.key.name,
                    if app.key.origin == BootOrigin::Project {
                        ui::t("Project")
                    } else {
                        ui::t("Local")
                    },
                    app.key.module,
                    status(&app.state).0
                );
                menu = menu.toggleable_entry(
                    label,
                    selected.key == key,
                    IconPosition::End,
                    None,
                    move |window, cx| {
                        let Some(panel) = owner
                            .upgrade()
                            .and_then(|owner| owner.read(cx).panel::<Self>(cx))
                        else {
                            return;
                        };
                        panel.update(cx, |this, cx| this.choose_target(&target, window, cx));
                    },
                );
            }
            menu
        });
        let label = format!("{} · {}", selected.key.name, selected.key.module);
        h_flex()
            .w_full()
            .flex_none()
            .p_1p5()
            .gap_1()
            .border_b_1()
            .border_color(cx.theme().colors().border)
            .child(
                Icon::new(IconName::Server)
                    .size(IconSize::Small)
                    .color(Color::Muted),
            )
            .child(
                div().flex_1().min_w_0().child(
                    ui::DropdownMenu::new_with_element(
                        "boot-choose",
                        div()
                            .min_w_0()
                            .flex_1()
                            .child(Label::new(label.clone()).truncate())
                            .into_any_element(),
                        menu,
                    )
                    .aria_label(ui::t("Services"))
                    .aria_value(label)
                    .tab_index(0)
                    .full_width(true)
                    .style(ui::DropdownStyle::Outlined),
                ),
            )
            .child(
                IconButton::toolbar("boot-refresh", IconName::RotateCw, ui::t("Refresh"))
                    .tooltip(Tooltip::text(ui::t("Refresh")))
                    .tab_index(0_isize)
                    .on_click(cx.listener(|this, _, _, cx| this.refresh(cx))),
            )
    }

    pub(super) fn reindexing(
        &self,
        key: &BootKey,
        form: &Form,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let border = cx.theme().colors().border;
        let mut field = |label: &'static str, control: &Entity<InputField>| {
            crate::java::visible_field(label, control.clone(), &self.form_scroll, None, window, cx)
        };
        v_flex()
            .w_full()
            .min_h_0()
            .flex_1()
            .child(
                h_flex()
                    .gap_2()
                    .flex_none()
                    .px_3()
                    .py_2()
                    .border_b_1()
                    .border_color(border)
                    .child(
                        Icon::new(IconName::Clock)
                            .size(IconSize::Small)
                            .color(Color::Accent),
                    )
                    .child(
                        Label::new(key.name.clone())
                            .weight(FontWeight::SEMIBOLD)
                            .truncate(),
                    )
                    .child(
                        Label::new(ui::t("Refreshing Spring services. Your draft is retained."))
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                    ),
            )
            .child(
                v_flex()
                    .id("boot-draft-waiting")
                    .flex_1()
                    .w_full()
                    .min_h_0()
                    .min_w_0()
                    .track_scroll(&self.form_scroll)
                    .overflow_y_scroll()
                    .gap_2()
                    .p_3()
                    .child(field_pair(
                        field("boot-name", &form.name),
                        field("boot-profiles", &form.profiles),
                    ))
                    .child(field_pair(
                        field("boot-cwd", &form.cwd),
                        field("boot-port", &form.port),
                    ))
                    .child(field_pair(
                        field("boot-vm_args", &form.vm_args),
                        field("boot-args", &form.args),
                    ))
                    .child(field("boot-environment", &form.environment))
                    .child(field_pair(
                        field("boot-management_port", &form.management_port),
                        field("boot-health_path", &form.health_path),
                    ))
                    .vertical_scrollbar_for(&self.form_scroll, window, cx),
            )
    }
}

impl BootWorkspace {
    pub(super) fn open_source(
        &mut self,
        key: &BootKey,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let message = ui::t("Java source is unavailable or outside this worktree");
        let Some(target) = self.targets.get(key).cloned().filter(|target| {
            self.selected.as_ref() == Some(key) && self.dashboard.read(cx).is_current(target, cx)
        }) else {
            return self.report(key.clone(), anyhow::anyhow!(message), cx);
        };
        let project = self.project.read(cx);
        let Some(path) = project
            .find_project_path(&target.source, cx)
            .filter(|path| {
                path.worktree_id == key.tree
                    && project::symbol_index::can_navigate(project, path, false, cx)
            })
        else {
            return self.report(key.clone(), anyhow::anyhow!(message), cx);
        };
        let revision = project.java_source_revision(key.tree);
        let request = self
            .project
            .update(cx, |project, cx| project.open_buffer(path.clone(), cx));
        self.navigation = Some(cx.spawn_in(window, async move |panel, cx| {
            let buffer = request.await;
            panel
                .update_in(cx, |panel, window, cx| {
                    panel.navigation = None;
                    if panel.selected.as_ref() != Some(&target.key) {
                        return;
                    }
                    let result = buffer.and_then(|buffer| {
                        let project = panel.project.read(cx);
                        ensure!(
                            panel.dashboard.read(cx).is_current(&target, cx)
                                && project.java_source_revision(target.key.tree) == revision
                                && project::symbol_index::can_navigate(project, &path, false, cx)
                                && project.absolute_path(&path, cx).as_ref()
                                    == Some(&target.source)
                                && project.get_open_buffer(&path, cx).as_ref() == Some(&buffer)
                                && !buffer.read(cx).is_dirty()
                                && !buffer.read(cx).has_conflict(),
                            "{message}"
                        );
                        let entry = project
                            .spring_project(target.key.tree)
                            .and_then(|slot| {
                                slot.main_classes.iter().find(|entry| {
                                    entry.location.path == target.source
                                        && entry.ty == target.key.main
                                        && entry.module == target.key.module
                                })
                            })
                            .context(message)?;
                        let point = language::point_from_lsp(entry.location.range.start);
                        use language::Bias;
                        let point = buffer.read(cx).clip_point_utf16(point, Bias::Left);
                        let position = buffer.read(cx).point_utf16_to_point(point);
                        let workspace = panel.workspace.upgrade().context(message)?;
                        ensure!(
                            crate::run_toolbar::current_workspace(
                                workspace.read(cx),
                                &panel.workspace,
                                cx
                            ) && !workspace.read(cx).persistence_suspended(),
                            "{message}"
                        );
                        let editor = workspace.update(cx, |workspace, cx| {
                            workspace.open_project_item::<editor::Editor>(
                                None, buffer, true, true, true, true, window, cx,
                            )
                        });
                        editor.update(cx, |editor, cx| {
                            editor.change_selections(
                                editor::SelectionEffects::scroll(
                                    editor::scroll::Autoscroll::center(),
                                ),
                                window,
                                cx,
                                |selections| selections.select_ranges([position..position]),
                            )
                        });
                        Ok(())
                    });
                    if let Err(error) = result {
                        panel.report(target.key, error, cx);
                    }
                })
                .log_err();
        }));
    }
}
