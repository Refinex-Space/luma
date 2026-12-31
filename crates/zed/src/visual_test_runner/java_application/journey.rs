use super::*;
use project::debugger::session::{Session, ThreadStatus};

const FILE: &str = "application/src/main/java/sample/launch/DebugJourney.java";
const CONFIGURATION: &str = "Debug Journey";

impl Scene<'_> {
    fn debug_frame(
        &self,
        file: &Path,
        method: &str,
        line: u64,
        local: Option<(&str, &str)>,
        cx: &VisualTestAppContext,
    ) -> Result<Entity<Session>> {
        let goal = format!("{method} at line {line}, local {local:?}");
        spring::wait_for(cx, 40, &goal, |cx| {
            let workspace = self.workspace.read(cx);
            let Some(active) = workspace
                .panel::<DebugPanel>(cx)
                .and_then(|panel| panel.read(cx).active_session())
            else {
                return Ok(None);
            };
            let state = active.read(cx).running_state().read(cx);
            let session = state.session().read(cx);
            ensure!(!session.is_terminated(), "Debugger stopped before {goal}");
            let Some(thread) = state.selected_thread_id() else {
                return Ok(None);
            };
            if session.thread_status(thread) != ThreadStatus::Stopped {
                return Ok(None);
            }
            let Some(frame) = session.top_step_in_frame(thread) else {
                return Ok(None);
            };
            if frame.line != line {
                return Ok(None);
            }
            ensure!(
                frame.name.contains(method),
                "Incorrect stack frame for {goal}"
            );
            let breakpoints = workspace.project().read(cx).breakpoint_store();
            let marker = breakpoints.read(cx).active_position();
            let selected = workspace
                .active_project_path(cx)
                .and_then(|path| workspace.project().read(cx).absolute_path(&path, cx));
            if selected.as_deref() != Some(file)
                || !marker.is_some_and(|position| {
                    position.path.as_ref() == file
                        && position.thread_id == thread
                        && position.stack_frame_id == frame.id
                        && position.session_id == session.session_id()
                })
            {
                return Ok(None);
            }
            let panes = state.visible_panes_for_test(cx);
            if panes
                .iter()
                .map(|item| item.as_ref())
                .ne([ui::t("Frames"), ui::t("Variables")])
            {
                return Ok(None);
            }
            if let Some((name, expected)) = local
                && state.variable_value_for_test(name, cx).as_deref() != Some(expected)
            {
                return Ok(None);
            }
            ensure!(
                session.process_id().is_some(),
                "The selected JVM must be identifiable"
            );
            Ok(Some(state.session().clone()))
        })
        .with_context(|| {
            cx.read(|cx| {
                let active = self
                    .workspace
                    .read(cx)
                    .panel::<DebugPanel>(cx)
                    .and_then(|panel| panel.read(cx).active_session());
                let Some(active) = active else {
                    return "No selected debugger".to_owned();
                };
                let state = active.read(cx).running_state().read(cx);
                let session = state.session().read(cx);
                let top = state
                    .selected_thread_id()
                    .and_then(|thread| session.top_step_in_frame(thread))
                    .map(|frame| frame.line);
                format!(
                    "State {:?}, last stop {:?}, generation {}, line {top:?}, panes {:?}",
                    state.thread_status(cx),
                    session.pause_reason(),
                    session.pause_generation(),
                    state.visible_panes_for_test(cx)
                )
            })
        })
    }

    pub(super) fn breakpoint_journey(
        &self,
        root: &Path,
        cx: &mut VisualTestAppContext,
    ) -> Result<()> {
        const NAME: &str = "Breakpoint Journey";
        let source = root.join("application/src/main/java/sample/launch/BreakpointJourney.java");
        ensure!(
            source.canonicalize()? == source
                && fs::read(&source)?
                    == include_bytes!(
                        "../../../../project/src/debugger/java/fixtures/launch/BreakpointJourney.java"
                    )
        );
        self.open_path(source.clone(), cx)?;
        let form = self.settings(cx)?;
        ensure!(form.jdk == Some(17) && form.name_focused);
        self.keys("cmd-a", cx);
        cx.simulate_input(self.handle.into(), NAME);
        self.keys("enter", cx);
        spring::wait_for(cx, 10, "selected breakpoint sample", |cx| {
            Ok(
                ApplicationPreview::is_selected(self.workspace.read(cx), self.tree, NAME, cx)
                    .then_some(()),
            )
        })?;
        let goto = |line: u32, cx: &mut VisualTestAppContext| -> Result<()> {
            self.handle.update(cx, |_, window, cx| {
                let editor = self
                    .workspace
                    .read(cx)
                    .active_item_as::<editor::Editor>(cx)
                    .context("sample editor")?;
                window.focus(&editor.focus_handle(cx), cx);
                editor.update(cx, |editor, cx| {
                    editor.go_to_singleton_buffer_point_silently(
                        language::Point::new(line - 1, 8),
                        window,
                        cx,
                    )
                });
                anyhow::Ok(())
            })?
        };
        let path: std::sync::Arc<Path> = source.as_path().into();
        let check = |expected: &[(u32, bool, bool)], cx: &VisualTestAppContext| -> Result<()> {
            let actual = cx.read(|cx| {
                let mut points = self
                    .workspace
                    .read(cx)
                    .project()
                    .read(cx)
                    .breakpoint_store()
                    .read(cx)
                    .source_breakpoints_from_path(&path, cx)
                    .into_iter()
                    .map(|point| {
                        (
                            point.row + 1,
                            point.state.is_temporary(),
                            point.state.is_enabled(),
                        )
                    })
                    .collect::<Vec<_>>();
                points.sort_unstable();
                points
            });
            ensure!(actual == expected, "Expected {expected:?}, got {actual:?}");
            Ok(())
        };
        let once = [(40, true, true)];
        let regular = [(22, false, true), (26, false, true)];
        let all = [(22, false, true), (26, false, true), (40, true, true)];
        goto(40, cx)?;
        self.keys("cmd-alt-shift-f8", cx);
        check(&once, cx)?;
        self.capture("01-temporary", cx)?;
        self.keys("cmd-alt-shift-f8", cx);
        check(&[], cx)?;
        self.capture("02-removed", cx)?;
        self.keys("cmd-alt-shift-f8 cmd-shift-f8 down", cx);
        check(&once, cx)?;
        self.capture("03-breakpoints", cx)?;
        self.keys("space", cx);
        check(&[(40, true, false)], cx)?;
        self.capture("04-disabled", cx)?;
        self.keys("space", cx);
        check(&once, cx)?;
        self.capture("05-reenabled", cx)?;
        self.keys("shift-escape", cx);
        for line in [22, 26] {
            goto(line, cx)?;
            self.keys("cmd-f8 cmd-alt-shift-f8", cx);
        }
        check(&all, cx)?;
        self.capture("06-regular", cx)?;
        self.keys("ctrl-d", cx);
        let session = self.debug_frame(&source, "BreakpointJourney.main", 22, None, cx)?;
        check(&all, cx)?;
        self.capture("07-main", cx)?;
        self.keys("f9", cx);
        ensure!(
            self.debug_frame(
                &source,
                "BreakpointJourney.add",
                40,
                Some(("round", "1")),
                cx
            )? == session
        );
        check(&all, cx)?;
        self.capture("08-hit", cx)?;
        self.keys("f9", cx);
        ensure!(
            self.debug_frame(
                &source,
                "BreakpointJourney.main",
                26,
                Some(("total", "6")),
                cx
            )? == session
        );
        check(&regular, cx)?;
        self.capture("09-resumed", cx)?;
        self.keys("f9", cx);
        spring::wait_for(cx, 20, "Java exit after exactly one temporary stop", |cx| {
            let state = session.read(cx);
            let output = state
                .output(Default::default())
                .0
                .map(|event| event.output.as_str())
                .collect::<String>();
            let store = self
                .workspace
                .read(cx)
                .project()
                .read(cx)
                .breakpoint_store();
            Ok((state.is_terminated()
                && state.process_exit_code() == Some(0)
                && store.read(cx).active_position().is_none()
                && output.contains("total=6"))
            .then_some(()))
        })?;
        check(&regular, cx)?;
        self.keys("cmd-shift-f8", cx);
        self.capture("10-after-exit", cx)?;
        Ok(())
    }

    pub(super) fn debug_journey(&self, root: &Path, cx: &mut VisualTestAppContext) -> Result<()> {
        let source = root.join(FILE);
        ensure!(
            source.canonicalize()? == source
                && fs::read(&source)?
                    == include_bytes!(
                        "../../../../project/src/debugger/java/fixtures/launch/DebugJourney.java"
                    )
        );
        self.open_path(source.clone(), cx)?;
        let form = self.settings(cx)?;
        ensure!(form.jdk == Some(17) && form.name_focused);
        self.keys("cmd-a", cx);
        cx.simulate_input(self.handle.into(), CONFIGURATION);
        self.arguments(cx)?;
        cx.simulate_input(self.handle.into(), "--uncaught");
        self.capture("01-configuration", cx)?;
        self.keys("enter", cx);
        spring::wait_for(cx, 10, "selected debug journey", |cx| {
            Ok(ApplicationPreview::is_selected(
                self.workspace.read(cx),
                self.tree,
                CONFIGURATION,
                cx,
            )
            .then_some(()))
        })?;
        self.handle.update(cx, |_, window, cx| {
            let editor = self
                .workspace
                .read(cx)
                .active_item_as::<editor::Editor>(cx)
                .context("DebugJourney editor")?;
            window.focus(&editor.focus_handle(cx), cx);
            editor.update(cx, |editor, cx| {
                editor.go_to_singleton_buffer_point_silently(
                    language::Point::new(23, 8),
                    window,
                    cx,
                );
            });
            anyhow::Ok(())
        })??;
        self.keys("cmd-f8", cx);
        self.capture("02-breakpoint", cx)?;
        self.keys("ctrl-d", cx);
        let session =
            self.debug_frame(&source, "DebugJourney.main", 24, Some(("base", "20")), cx)?;
        self.capture("03-main", cx)?;
        let editor = cx
            .read(|cx| self.workspace.read(cx).active_item_as::<editor::Editor>(cx))
            .context("selected source")?;
        let location = |cx: &mut VisualTestAppContext| {
            editor.update(cx, |editor, cx| {
                (
                    editor.scroll_position(cx).x,
                    *editor.selections.newest_anchor(),
                )
            })
        };
        let before = location(cx);
        self.keys("shift-f7", cx);
        let menu = spring::wait_for(cx, 10, "Smart Step Into call targets", |cx| {
            let panel = self
                .workspace
                .read(cx)
                .panel::<DebugPanel>(cx)
                .context("debug panel")?;
            let active = panel.read(cx).active_session().context("debug session")?;
            Ok(active.read(cx).running_state().read(cx).step_into_menu())
        })?;
        ensure!(cx.read(|cx| menu.read(cx).selected_index()) == Some(1));
        self.keys("down", cx);
        ensure!(cx.read(|cx| menu.read(cx).selected_index()) == Some(2));
        self.capture("04-second-call", cx)?;
        let preview = location(cx);
        ensure!(
            preview.1 == before.1,
            "A call preview moved the source selection"
        );
        if self.output.ends_with("short") {
            ensure!(
                preview.0 > before.0,
                "The narrow editor did not reveal the end of the second call"
            );
        }
        self.keys("escape", cx);
        let after = location(cx);
        ensure!(
            after.1 == before.1 && (after.0 - before.0).abs() < 0.01,
            "Cancelled call preview changed the editor"
        );
        self.keys("shift-f7", cx);
        spring::wait_for(cx, 10, "reopened call menu", |cx| {
            let panel = self
                .workspace
                .read(cx)
                .panel::<DebugPanel>(cx)
                .context("debug panel")?;
            let active = panel.read(cx).active_session().context("debug session")?;
            Ok(active.read(cx).running_state().read(cx).step_into_menu())
        })?;
        self.keys("down enter", cx);
        ensure!(
            self.debug_frame(
                &source,
                "DebugJourney.credit",
                49,
                Some(("amount", "20")),
                cx
            )? == session
        );
        self.capture("05-credit", cx)?;
        self.keys("f8", cx);
        self.debug_frame(
            &source,
            "DebugJourney.credit",
            50,
            Some(("adjusted", "24")),
            cx,
        )?;
        self.open("library", root, cx)?;
        self.keys("alt-f10", cx);
        self.debug_frame(
            &source,
            "DebugJourney.credit",
            50,
            Some(("adjusted", "24")),
            cx,
        )?;
        self.capture("06-execution-point", cx)?;
        session.update(cx, |session, cx| {
            let changes = session
                .exception_breakpoints()
                .filter(|(filter, enabled)| *enabled != (filter.filter == "uncaught"))
                .map(|(filter, _)| filter.filter.clone())
                .collect::<Vec<_>>();
            for filter in changes {
                session.toggle_exception_breakpoint(&filter, cx);
            }
        });
        self.keys("shift-f8", cx);
        self.debug_frame(&source, "DebugJourney.main", 24, None, cx)?;
        self.capture("07-caller", cx)?;
        self.keys("f9", cx);
        self.debug_frame(
            &source,
            "DebugJourney.review",
            61,
            Some(("total", "42")),
            cx,
        )?;
        ensure!(
            cx.read(|cx| serde_json::to_value(session.read(cx).pause_reason()))? == "exception"
        );
        self.capture("08-exception", cx)?;
        self.keys("f9", cx);
        spring::wait_for(cx, 20, "uncaught JVM exit and marker removal", |cx| {
            let session = session.read(cx);
            let project = self.workspace.read(cx).project().read(cx);
            let output = session
                .output(Default::default())
                .0
                .map(|event| event.output.as_str())
                .collect::<String>();
            Ok((session.is_terminated()
                && project
                    .breakpoint_store()
                    .read(cx)
                    .active_position()
                    .is_none()
                && output.contains("total=42")
                && output.contains("IllegalStateException")
                && !output.contains("after review"))
            .then_some(()))
        })?;
        spring::wait_for(cx, 8, "failed program output in the debug window", |cx| {
            let workspace = self.workspace.read(cx);
            let panel = workspace.panel::<DebugPanel>(cx).context("debugger")?;
            ensure!(
                workspace.is_panel_visible(panel.entity_id(), cx),
                "Failed application output was hidden, reason {:?}, code {:?}",
                session.read(cx).end_reason(),
                session.read(cx).process_exit_code()
            );
            let active = panel
                .read(cx)
                .active_session()
                .context("preserved session")?;
            let state = active.read(cx).running_state().read(cx);
            let content = state.console().read(cx).editor().read(cx).text(cx);
            Ok((state.session() == &session
                && session.read(cx).process_exit_code() == Some(1)
                && state
                    .visible_panes_for_test(cx)
                    .iter()
                    .any(|pane| pane == ui::t("Console"))
                && content.contains("IllegalStateException")
                && content.contains("total=42"))
            .then_some(()))
        })?;
        self.capture("09-exit", cx)?;
        println!(
            "Verified native smart step, two panes, actual locals, return to the execution point, exception and console"
        );
        Ok(())
    }
}
