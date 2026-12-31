use super::*;
use debugger_ui::spring_dashboard::{self as services, Drive, ServicePreview};
use project::spring::{
    SpringStatus,
    dashboard::{BootApp, BootKey, BootOrigin, BootState},
};
use project::trusted_worktrees::PathTrust;

const CLASS: &str = "com.example.multimodule.application.DemoApplication";
const DEMO: &str =
    "application/src/main/java/com/example/multimodule/application/DemoApplication.java";
const PROFILE: &str = "Local orders";

impl Scene<'_> {
    fn drive_service(
        &self,
        key: &BootKey,
        command: Drive,
        cx: &mut VisualTestAppContext,
    ) -> Result<()> {
        self.handle.update(cx, |_, window, cx| {
            self.workspace.update(cx, |workspace, cx| {
                services::drive(workspace, key, command, window, cx)
            })
        })?
    }

    fn app_state(
        &self,
        key: &BootKey,
        cx: &VisualTestAppContext,
        ready: impl Fn(&BootApp) -> bool,
    ) -> Result<BootApp> {
        spring::wait_for(cx, 45, "application state", |cx| {
            let workspace = self.workspace.read(cx);
            let active = services::selected(workspace, cx)?;
            if let Some(active) = &active {
                ensure!(active.key == *key, "The selected service changed");
                ensure!(
                    !matches!(active.state, BootState::Failed | BootState::Exited(_)),
                    "Service failed to start: {:?}",
                    active.state
                );
            }
            Ok(active.filter(|app| ready(app)))
        })
    }

    fn enter_spring_field(
        &self,
        field: fn(&ApplicationPreview) -> bool,
        value: &str,
        cx: &mut VisualTestAppContext,
    ) -> Result<()> {
        for _ in 0..24 {
            self.keys("tab", cx);
            if self.view(cx)?.is_some_and(|view| field(&view)) {
                self.keys("cmd-a", cx);
                cx.simulate_input(self.handle.into(), value);
                return Ok(());
            }
        }
        anyhow::bail!("Expected an editable Spring Boot option")
    }

    fn check_debug_console(&self, app: &BootApp, cx: &VisualTestAppContext) -> Result<()> {
        spring::wait_for(
            cx,
            12,
            "one startup message in the selected Spring debug console",
            |cx| {
                let owner = self.workspace.read(cx);
                let panel = owner.panel::<DebugPanel>(cx).context("Spring debugger")?;
                let Some(active) = panel.read(cx).active_session() else {
                    return Ok(None);
                };
                let state = active.read(cx).running_state().read(cx);
                let session = state.session().read(cx);
                if !owner.is_panel_visible(panel.entity_id(), cx)
                    || session.process_id() != app.pid
                    || session.is_terminated()
                {
                    return Ok(None);
                }
                let panes = state.visible_panes_for_test(cx);
                ensure!(
                    panes
                        .iter()
                        .map(|label| label.as_ref())
                        .eq([ui::t("Frames"), ui::t("Console")]),
                    "Spring Boot should show Frames and Console while running: {panes:?}"
                );
                let output = state.console().read(cx).editor().read(cx).text(cx);
                let starts = output
                    .lines()
                    .filter(|line| line.contains("Started DemoApplication"))
                    .count();
                ensure!(starts <= 1, "A launch appeared twice in the console");
                Ok((starts == 1).then_some(()))
            },
        )
    }

    fn restart_from_structure(&self, cx: &mut VisualTestAppContext) -> Result<()> {
        use settings_ui::ProjectStructurePreview;
        let target = cx
            .read(|cx| self.workspace.read(cx).active_project_path(cx))
            .context("Active Boot source")?;
        cx.dispatch_action(
            self.handle.into(),
            workspace::OpenProjectStructure {
                target: Some(target.clone()),
                ..Default::default()
            },
        );
        let structure = spring::wait_for(cx, 15, "Project Structure window", |cx| {
            Ok(cx.windows().into_iter().find(|handle| {
                ProjectStructurePreview::read(*handle, cx).is_some_and(|view| !view.loading)
            }))
        })?;
        cx.update(|cx| ProjectStructurePreview::stage_compiler(structure, target, cx))?;
        spring::wait_for(cx, 15, "Staged JDK in Project Structure", |cx| {
            Ok(ProjectStructurePreview::read(structure, cx).filter(|view| {
                view.dirty
                    && !view.loading
                    && view.repair == Some(project::java_runtime::JdkRole::Spring)
            }))
        })?;
        for _ in 0..3 {
            cx.update_window(structure, |_, window, cx| window.simulate_next_frame(cx))?;
            cx.run_until_parked();
        }
        super::super::java_structure::capture(structure, "03a-spring-tools", self.output, cx)?;
        cx.update(|cx| ProjectStructurePreview::apply_and_restart_spring(structure, cx))?;
        spring::wait_for(cx, 15, "Project Structure writer", |cx| {
            Ok(ProjectStructurePreview::read(structure, cx).filter(|view| !view.dirty))
        })?;
        let applied: Value = serde_json::from_slice(&fs::read(paths::settings_file())?)?;
        let root = env::current_dir()?.join("workspace");
        let roles = &applied["jdk"]["projects"][root.to_str().context("root")?];
        ensure!(
            roles["compiler"].is_string()
                && roles["compiler"] == roles["sdk"]
                && roles["spring"] != roles["sdk"]
        );
        cx.update_window(structure, |_, window, _| window.remove_window())?;
        cx.run_until_parked();
        Ok(())
    }

    pub(super) fn services(
        &self,
        root: &Path,
        installed: bool,
        cx: &mut VisualTestAppContext,
    ) -> Result<()> {
        let project = cx.read(|cx| self.workspace.read(cx).project().clone());
        let source = root.join(DEMO);
        self.open_path(source.clone(), cx)?;
        spring::wait_for(cx, 60, "Spring launch model", |cx| {
            let Some(slot) = project.read(cx).spring_project(self.tree) else {
                return Ok(None);
            };
            if matches!(slot.status, SpringStatus::Failed(_)) {
                anyhow::bail!("Spring Tools failed during project import")
            }
            Ok((if installed {
                slot.main_classes
                    .iter()
                    .any(|entry| entry.location.path == source && entry.ty == CLASS)
            } else {
                slot.status == SpringStatus::NotConfigured
            })
            .then_some(()))
        })?;
        let item = cx
            .read(|cx| {
                self.workspace
                    .read(cx)
                    .active_item(cx)
                    .map(|item| item.item_id())
            })
            .context("editor")?;
        self.capture("01-boot-source", cx)?;
        self.keys("cmd-8", cx);
        spring::wait_for(cx, 8, "Services tool window", |cx| {
            let workspace = self.workspace.read(cx);
            ensure!(
                workspace
                    .active_item(cx)
                    .is_some_and(|active| active.item_id() == item),
                "Services replaced the active editor"
            );
            Ok(ServicePreview::read(workspace, cx).filter(|state| state.visible))
        })?;
        if !installed {
            self.capture("02-missing-tools", cx)?;
            let form = self.settings(cx)?;
            ensure!(form.ready && !form.spring && form.jdk == Some(17));
            self.capture("03-java-available", cx)?;
            self.keys("escape", cx);
            ensure!(self.view(cx)?.is_none());
            self.capture("04-return-to-services", cx)?;
            return Ok(());
        }
        let default = spring::wait_for(cx, 12, "active editor service", |cx| {
            services::selected(self.workspace.read(cx), cx)
        })?;
        ensure!(
            default.key.tree == self.tree && default.key.main == CLASS && default.source == source
        );
        self.capture("02-services", cx)?;
        self.keys("enter", cx);
        self.keys("cmd-a", cx);
        cx.simulate_input(self.handle.into(), "Draft orders");
        let draft = |cx: &App| {
            ServicePreview::read(self.workspace.read(cx), cx).is_some_and(|preview| {
                preview.draft_name.as_deref() == Some("Draft orders")
                    && preview.selected.as_ref() == Some(&default.key)
            })
        };
        ensure!(cx.read(draft), "Could not edit the selected service");
        self.capture("03-draft", cx)?;
        let original = cx
            .read(|cx| spring::server(project.read(cx), self.tree, cx))
            .context("No Spring Tools process to restart")?;
        self.restart_from_structure(cx)?;
        spring::wait_for(
            cx,
            10,
            "Explicit Spring restart after compiler-only change",
            |_| Ok((original.process_id().is_none() && !original.is_connected()).then_some(())),
        )?;
        ensure!(cx.read(draft), "Reindex discarded a draft");
        self.capture("04-indexing", cx)?;
        spring::wait_for(cx, 75, "draft after reindex", |cx| {
            let state = ServicePreview::read(self.workspace.read(cx), cx);
            Ok((state.is_some_and(|state| !state.drafts_suspended)
                && original.process_id().is_none()
                && !original.is_connected()
                && spring::server(project.read(cx), self.tree, cx)
                    .is_some_and(|current| current.server_id() != original.server_id())
                && draft(cx)
                && services::selected(self.workspace.read(cx), cx)?.is_some())
            .then_some(()))
        })?;
        self.capture("05-reindexed", cx)?;
        self.drive_service(&default.key, Drive::Reset, cx)?;
        cx.run_until_parked();
        ensure!(!cx.read(draft), "Reset kept the unsaved name");
        self.open_path(source.clone(), cx)?;
        let form = self.settings(cx)?;
        ensure!(
            form.ready && form.spring && form.name_focused && form.jdk == Some(17),
            "Missing Spring Boot fields"
        );
        self.keys("cmd-a", cx);
        cx.simulate_input(self.handle.into(), PROFILE);
        self.enter_spring_field(|view| view.profiles_focused, "local, smoke", cx)?;
        self.enter_spring_field(|view| view.port_focused, "65537", cx)?;
        self.keys("enter", cx);
        ensure!(self.view(cx)?.is_some_and(|view| view.invalid));
        self.capture("06-invalid-port", cx)?;
        self.keys("cmd-a", cx);
        cx.simulate_input(self.handle.into(), "0");
        self.enter_spring_field(
            |view| view.vm_focused,
            "-Xmx256m -Djava.awt.headless=true",
            cx,
        )?;
        self.enter_spring_field(
            |view| view.arguments_focused,
            "--server.address=127.0.0.1 --spring.application.name=orders",
            cx,
        )?;
        self.capture("07-boot-configuration", cx)?;
        self.keys("enter", cx);
        let saved = spring::wait_for(cx, 12, "Java selection and service projection", |cx| {
            let workspace = self.workspace.read(cx);
            if !ApplicationPreview::is_selected(workspace, self.tree, PROFILE, cx) {
                return Ok(None);
            }
            Ok(services::apps(workspace, cx)?
                .into_iter()
                .find(|app| app.key.origin == BootOrigin::Project && app.key.name == PROFILE))
        })?;
        ensure!(
            saved.key.module == default.key.module
                && saved.source == source
                && saved.config.profiles == ["local", "smoke"]
                && saved.config.port == Some(0)
        );
        self.open("library", root, cx)?;
        self.keys("ctrl-r", cx);
        let live = |app: &BootApp| {
            app.state == BootState::Running && app.pid.is_some() && !app.ports.is_empty()
        };
        let running = self.app_state(&saved.key, cx, live)?;
        ensure!(!running.debug && running.config == saved.config);
        self.capture("08-service-running", cx)?;
        self.keys("cmd-r", cx);
        let replacement = self.app_state(&saved.key, cx, |app| {
            live(app) && app.generation > running.generation
        })?;
        ensure!(replacement.pid != running.pid && replacement.config == running.config);
        self.capture("09-service-restarted", cx)?;
        self.keys("cmd-f2", cx);
        self.app_state(&saved.key, cx, |app| app.state == BootState::Stopped)?;
        self.capture("10-service-stopped", cx)?;
        self.open("library", root, cx)?;
        self.keys("ctrl-d", cx);
        let debugging = self.app_state(&saved.key, cx, |app| live(app) && app.debug)?;
        ensure!(debugging.config == saved.config && debugging.generation > replacement.generation);
        self.check_debug_console(&debugging, cx)?;
        self.capture("11-service-debug", cx)?;
        self.handle.update(cx, |_, window, cx| {
            let context = self.workspace.read(cx).key_context(cx);
            let rendered = window.context_stack();
            let bound = rendered
                .iter()
                .any(|context| context.contains("debugger_session"));
            let available = window.is_action_available(&debugger_ui::RerunSession, cx);
            println!(
                "Restart with session={}, thread={}, rendered={bound}, action={available}",
                context.contains("debugger_session"),
                context.contains("debugger_running") || context.contains("debugger_stopped")
            );
            ensure!(
                bound && available && context.contains("debugger_session"),
                "Missing session controls during Java launch"
            );
            anyhow::Ok(())
        })??;
        self.keys("cmd-r", cx);
        let restarted = self.app_state(&saved.key, cx, |app| {
            live(app) && app.debug && app.generation > debugging.generation
        })?;
        ensure!(restarted.config == debugging.config && restarted.pid != debugging.pid);
        self.check_debug_console(&restarted, cx)?;
        self.capture("12-debug-restarted", cx)?;
        self.keys("cmd-8", cx);
        self.drive_service(&default.key, Drive::Select, cx)?;
        self.capture("12a-other-service", cx)?;
        let active_debugger = cx
            .read(|cx| {
                let panel = self.workspace.read(cx).panel::<DebugPanel>(cx)?;
                let active = panel.read(cx).active_session()?;
                Some(active.read(cx).session(cx))
            })
            .context("Missing active debug session")?;
        let verify_active = |cx: &App| {
            let apps = services::apps(self.workspace.read(cx), cx)?;
            ensure!(
                !active_debugger.read(cx).is_terminated(),
                "Other session was terminated"
            );
            ensure!(
                apps.iter().any(|app| app.key == saved.key
                    && app.pid == restarted.pid
                    && app.generation == restarted.generation
                    && live(app))
                    && apps
                        .iter()
                        .any(|app| app.key == default.key && !app.state.active()),
                "Command on the idle service affected another launch"
            );
            anyhow::Ok(())
        };
        self.keys("cmd-f2", cx);
        cx.read(verify_active)?;
        self.keys("enter", cx);
        self.keys("cmd-r", cx);
        cx.dispatch_action(self.handle.into(), debugger_ui::RerunSession);
        cx.run_until_parked();
        let observed = Instant::now();
        spring::wait_for(cx, 6, "stable concurrent debug process", |cx| {
            verify_active(cx)?;
            Ok((observed.elapsed() >= std::time::Duration::from_secs(1)).then_some(()))
        })?;
        self.keys("escape", cx);
        self.drive_service(&saved.key, Drive::Select, cx)?;
        self.keys("cmd-f2", cx);
        self.app_state(&saved.key, cx, |app| app.state == BootState::Stopped)?;
        self.open("library", root, cx)?;
        self.keys("cmd-8", cx);
        self.drive_service(&saved.key, Drive::Select, cx)?;
        self.capture("13-finished", cx)?;
        self.keys(if ui::is_chinese() { "cmd-down" } else { "f4" }, cx);
        spring::wait_for(cx, 8, "main method from Services", |cx| {
            let owner = self.workspace.read(cx);
            let file = owner
                .active_project_path(cx)
                .and_then(|path| project.read(cx).absolute_path(&path, cx));
            let Some(editor) = owner.active_item_as::<editor::Editor>(cx) else {
                return Ok(None);
            };
            use language::ToPoint as _;
            let editor = editor.read(cx);
            let Some((buffer, anchor)) = editor
                .buffer()
                .read(cx)
                .text_anchor_for_position(editor.selections.newest_anchor().head(), cx)
            else {
                return Ok(None);
            };
            let point = anchor.to_point(buffer.read(cx));
            Ok((file.as_ref() == Some(&source) && point.row + 1 == saved.line).then_some(()))
        })?;
        self.capture("14-open-source", cx)?;
        Ok(())
    }

    pub(super) fn stop_services(&self, cx: &mut VisualTestAppContext) -> Result<()> {
        let project = cx.read(|cx| self.workspace.read(cx).project().clone());
        let dashboard = project.update(cx, |project, cx| project.spring_dashboard(cx));
        dashboard.update(cx, |dashboard, cx| {
            for app in dashboard
                .apps(cx)
                .into_iter()
                .filter(|app| app.state.active())
            {
                dashboard.stop(&app.key, cx);
            }
        });
        spring::wait_for(cx, 14, "service cleanup", |cx| {
            Ok(dashboard
                .read(cx)
                .apps(cx)
                .iter()
                .all(|app| !app.state.active())
                .then_some(()))
        })?;
        let server = cx.read(|cx| spring::server(project.read(cx), self.tree, cx));
        cx.update(|cx| {
            let trust = TrustedWorktrees::try_get_global(cx).context("trust store")?;
            let store = project.read(cx).worktree_store();
            trust.update(cx, |trust, cx| {
                trust.restrict(
                    store.downgrade(),
                    [PathTrust::Worktree(self.tree)].into_iter().collect(),
                    cx,
                )
            });
            anyhow::Ok(())
        })?;
        cx.run_until_parked();
        if let Some(server) = server {
            spring::wait_for(cx, 12, "Spring Tools shutdown after revocation", |_| {
                Ok((server.process_id().is_none() && !server.is_connected()).then_some(()))
            })?;
        }
        ensure!(
            cx.read(|cx| ServicePreview::read(self.workspace.read(cx), cx)
                .is_none_or(|panel| panel.fields == 0 && panel.selected.is_none())),
            "Revocation must discard drafts"
        );
        Ok(())
    }
}
