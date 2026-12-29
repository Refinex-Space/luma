use super::*;
use anyhow::ensure;
use editor::{Editor, MultiBufferOffset, SelectionEffects};
use image::{
    ImageEncoder as _,
    codecs::png::{CompressionType, FilterType, PngEncoder},
};
use project::trusted_worktrees::{self, PathTrust, TrustedWorktrees};
use serde_json::json;
use std::fs;
use theme::ActiveTheme as _;
use workspace::dock::{PanelActivity, PanelCount, PanelHandle, PanelSizeState};

const ORIGINAL: &str = "print('😀') # trailing comment\n";
const COMMENT: &str = "# trailing comment";
const FIXED: &str = "# trailing comment\nprint('😀')\n";
const WARNING: &str = "def available(item):\n    return item is 42\n";
const CLEAN: &str = "print('ok')\n";
const PANEL: &str = "CodeQualityPanel";
const PREVIEW: &str = "QualityFixPreview";
const HEIGHT: f32 = 420.;

pub(super) fn requested(output: &Path) -> bool {
    output.ends_with("inspection-dark") || output.ends_with("inspection-light")
}

fn action(
    handle: WindowHandle<MultiWorkspace>,
    name: &str,
    cx: &mut VisualTestAppContext,
) -> Result<()> {
    println!("Action {name}");
    let action = cx.read(|cx| cx.build_action(name, None))?;
    cx.update_window(handle.into(), |_, window, cx| {
        window.dispatch_action(action, cx)
    })?;
    cx.run_until_parked();
    Ok(())
}

fn open(
    handle: WindowHandle<MultiWorkspace>,
    path: &Path,
    cx: &mut VisualTestAppContext,
) -> Result<Entity<Editor>> {
    let workspace = handle.update(cx, |multi, _, _| multi.workspace().clone())?;
    let path = spring::wait_for(cx, 10, "inspection fixture", |cx| {
        let project = workspace.read(cx).project().read(cx);
        Ok(project
            .find_project_path(path, cx)
            .filter(|path| project.entry_for_path(path, cx).is_some()))
    })?;
    let task = cx.update_window(handle.into(), |_, window, cx| {
        workspace.update(cx, |workspace, cx| {
            workspace.open_path(path, None, true, window, cx)
        })
    })?;
    cx.background_executor.allow_parking();
    let opened = cx.foreground_executor.block_test(task);
    cx.background_executor.forbid_parking();
    opened?
        .downcast::<Editor>()
        .context("Expected Python editor")
}

struct Preview<'a> {
    handle: WindowHandle<MultiWorkspace>,
    panel: Arc<dyn PanelHandle>,
    editor: Entity<Editor>,
    output: &'a Path,
}

impl Preview<'_> {
    fn draw(&self, cx: &mut VisualTestAppContext) -> Result<()> {
        cx.run_until_parked();
        cx.advance_clock(Duration::from_millis(220));
        self.redraw(cx)
    }

    fn redraw(&self, cx: &mut VisualTestAppContext) -> Result<()> {
        for _ in 0..2 {
            self.handle.update(cx, |_, window, cx| {
                window.simulate_next_frame(cx);
                window.refresh();
            })?;
            cx.run_until_parked();
        }
        Ok(())
    }

    fn press(&self, keys: &str, cx: &mut VisualTestAppContext) -> Result<()> {
        println!("Keys {keys}");
        cx.simulate_keystrokes(self.handle.into(), keys);
        self.draw(cx)
    }

    fn hover(&self, x: f32, from_bottom: f32, cx: &mut VisualTestAppContext) -> Result<()> {
        let target = self.handle.update(cx, |_, window, _| {
            point(px(x), window.viewport_size().height - px(from_bottom))
        })?;
        cx.simulate_mouse_move(self.handle.into(), target, None, Modifiers::none());
        cx.advance_clock(Duration::from_millis(750));
        Ok(())
    }

    fn expect(
        &self,
        activity: PanelActivity,
        issues: usize,
        cx: &VisualTestAppContext,
    ) -> Result<()> {
        let status = cx.read(|cx| self.panel.button_status(cx));
        ensure!(
            status.activity == activity
                && status.count == (issues > 0).then_some(PanelCount::Issues(issues)),
            "Expected {activity:?} with {issues} issues, found {status:?}"
        );
        Ok(())
    }

    fn wait(&self, cx: &VisualTestAppContext) -> Result<()> {
        spring::wait_for(cx, 60, "local Code Quality runtime", |cx| {
            Ok((self.panel.button_status(cx).activity != PanelActivity::Running).then_some(()))
        })
    }

    fn capture(&self, name: &str, focus: &str, cx: &mut VisualTestAppContext) -> Result<()> {
        let pixels = cx.capture_screenshot(self.handle.into())?;
        let png = fs::File::create_new(self.output.join(format!("{name}.png")))?;
        PngEncoder::new_with_quality(png, CompressionType::Fast, FilterType::Sub).write_image(
            &pixels,
            pixels.width(),
            pixels.height(),
            image::ExtendedColorType::Rgba8,
        )?;
        self.handle.update(cx, |multi, window, cx| -> Result<()> {
            let contexts = window.context_stack();
            let status = self.panel.button_status(cx);
            println!(
                "Capture {name} {:?} active={} focus={contexts:?} {status:?}",
                window.viewport_size(),
                window.is_window_active()
            );
            ensure!(!window.is_window_active(), "Window activated at {name}");
            ensure!(
                contexts.iter().any(|entry| entry.contains(focus)),
                "Expected {focus} at {name}"
            );
            ensure!(
                multi.workspace().read(cx).notification_ids().is_empty(),
                "Unexpected workspace notification at {name}"
            );
            let modal = multi
                .workspace()
                .update(cx, |workspace, cx| workspace.has_active_modal(window, cx));
            ensure!(modal == (focus == PREVIEW), "Unexpected dialog at {name}");
            Ok(())
        })?
    }

    fn frame(
        &self,
        name: &str,
        focus: &str,
        text: &str,
        cx: &mut VisualTestAppContext,
    ) -> Result<()> {
        self.draw(cx)?;
        self.capture(name, focus, cx)?;
        self.handle.update(cx, |multi, _, cx| -> Result<()> {
            let workspace = multi.workspace().read(cx);
            ensure!(workspace.active_item_as::<Editor>(cx).as_ref() == Some(&self.editor));
            ensure!(
                workspace
                    .bottom_dock()
                    .read(cx)
                    .visible_panel()
                    .is_some_and(|panel| panel.panel_id() == self.panel.panel_id())
            );
            ensure!(
                self.editor.read(cx).text(cx) == text,
                "Unexpected buffer at {name}"
            );
            Ok(())
        })?
    }

    fn diagnostics(&self, rows: &[u32], cx: &VisualTestAppContext) -> Result<()> {
        cx.read(|cx| {
            let buffer = self
                .editor
                .read(cx)
                .active_buffer(cx)
                .context("Missing Python buffer")?;
            let snapshot = buffer.read(cx).snapshot();
            let mut found = Vec::new();
            let entries =
                snapshot.diagnostics_in_range::<_, language::Point>(0..snapshot.len(), false);
            for entry in entries {
                ensure!(entry.diagnostic.source.as_deref() == Some("Sonar · Luma Code Quality"));
                ensure!(matches!(
                    &entry.diagnostic.code,
                    Some(lsp::NumberOrString::String(rule)) if rule == "python:S139"
                ));
                found.push(entry.range.start.row);
            }
            ensure!(
                found == rows,
                "Expected python:S139 at {rows:?}, got {found:?}"
            );
            println!("Verified python:S139 rows={found:?}");
            Ok(())
        })
    }

    fn menu(&self, cx: &mut VisualTestAppContext) -> Result<()> {
        let target = self.handle.update(cx, |_, window, _| {
            let scale = window.scale_factor();
            let viewport = window.viewport_size();
            let panel = window
                .painted_quads()
                .into_iter()
                .map(|quad| quad.bounds.map(|value| px(value.0 / scale)))
                .find(|bounds| {
                    bounds.size.width > viewport.width - px(100.)
                        && (bounds.size.height - px(HEIGHT)).abs() < px(8.)
                })
                .context("Missing Code Quality dock surface")?;
            println!("Analyze toolbar {panel:?}");
            let offset = if viewport.width < px(760.) { 73. } else { 94. };
            anyhow::Ok(point(panel.right() - px(offset), panel.top() + px(15.)))
        })??;
        cx.simulate_click(self.handle.into(), target, Modifiers::none());
        Ok(())
    }

    fn review(&self, cx: &mut VisualTestAppContext) -> Result<()> {
        let target = self.handle.update(cx, |_, window, cx| {
            let scale = window.scale_factor();
            let surface = gpui::Background::from(cx.theme().colors().editor_background);
            window
                .painted_quads()
                .into_iter()
                .find_map(|quad| {
                    let bounds = quad.bounds.map(|value| px(value.0 / scale));
                    (quad.background == surface
                        && bounds.size.width > px(260.)
                        && (px(85.)..px(210.)).contains(&bounds.size.height)
                        && bounds.top() > window.viewport_size().height - px(HEIGHT))
                    .then(|| {
                        println!("Review quick fix {bounds:?}");
                        point(bounds.center().x, bounds.bottom() - px(21.))
                    })
                })
                .context("Missing quick-fix card")
        })??;
        cx.simulate_click(self.handle.into(), target, Modifiers::none());
        Ok(())
    }

    fn keyboard_cancel(&self, cx: &mut VisualTestAppContext) -> Result<()> {
        let focused = |cx: &mut VisualTestAppContext| {
            self.handle
                .update(cx, |_, window, cx| window.focused(cx))?
                .context("Missing preview focus")
        };
        let dialog = focused(cx)?;
        self.press("tab", cx)?;
        self.frame("07b-keyboard", PREVIEW, ORIGINAL, cx)?;
        let cancel = focused(cx)?;
        ensure!(
            cancel != dialog,
            "Tab did not move focus into the preview buttons"
        );
        self.press("shift-tab", cx)?;
        self.frame("07c-reverse", PREVIEW, ORIGINAL, cx)?;
        let apply = focused(cx)?;
        ensure!(
            apply != cancel && apply != dialog,
            "Shift-Tab did not reach the other button"
        );
        self.press("tab", cx)?;
        ensure!(focused(cx)? == cancel, "Tab did not return to Cancel");
        let keystroke =
            cx.read(|cx| gpui::Keystroke::parse_with_os("enter", cx.platform_info().os))?;
        cx.simulate_keystrokes(self.handle.into(), "enter");
        cx.simulate_event(self.handle.into(), gpui::KeyUpEvent { keystroke });
        self.frame("07d-cancel-key", PANEL, ORIGINAL, cx)?;
        self.expect(PanelActivity::Completed, 1, cx)?;
        self.diagnostics(&[0], cx)?;
        println!("Verified preview Tab, Shift-Tab and Enter on Cancel");
        Ok(())
    }

    fn check_selection(&self, path: &Path, cx: &mut VisualTestAppContext) -> Result<()> {
        self.handle.update(cx, |multi, _, cx| {
            let position = lsp::Position::new(0, 12);
            let selected =
                spring::selected(multi.workspace().read(cx), path, position, COMMENT, cx);
            ensure!(
                selected.as_ref() == Some(&self.editor),
                "Expected the S139 selection"
            );
            anyhow::Ok(())
        })?
    }

    fn details(&self, cx: &mut VisualTestAppContext) -> Result<()> {
        let target = self.handle.update(cx, |_, window, cx| {
            let selected = gpui::Background::from(cx.theme().colors().ghost_element_selected);
            let scale = window.scale_factor();
            let size = window.viewport_size();
            window
                .painted_quads()
                .into_iter()
                .filter(|quad| quad.background == selected)
                .map(|quad| quad.bounds.map(|value| px(value.0 / scale)))
                .find(|bounds| {
                    bounds.top() > size.height - px(HEIGHT)
                        && bounds.size.width > size.width - px(110.)
                        && bounds.size.height < px(32.)
                })
                .map(|bounds| bounds.center())
                .context("Missing selected issue")
        })??;
        cx.simulate_click(self.handle.into(), target, Modifiers::none());
        Ok(())
    }

    fn report(
        &self,
        name: &str,
        title: &str,
        status: &str,
        cx: &mut VisualTestAppContext,
    ) -> Result<()> {
        self.draw(cx)?;
        self.report_now(name, title, status, cx)
    }

    fn report_now(
        &self,
        name: &str,
        title: &str,
        status: &str,
        cx: &mut VisualTestAppContext,
    ) -> Result<()> {
        self.capture(name, "Diagnostics", cx)?;
        self.handle.update(cx, |multi, _, cx| {
            let workspace = multi.workspace().read(cx);
            let item = workspace.active_item(cx).context("Missing report tab")?;
            let description = item.tab_tooltip_text(cx).context("Missing report status")?;
            println!("Report {name} {description}");
            ensure!(
                description.contains(title) && description.contains(status),
                "Expected {title} / {status} at {name}"
            );
            let counts = workspace.project().read(cx).diagnostic_summary(false, cx);
            ensure!(counts.error_count == 0 && counts.warning_count == 1);
            anyhow::Ok(())
        })?
    }

    fn click_notice(&self, offset: f32, cx: &mut VisualTestAppContext) -> Result<()> {
        let target = self.handle.update(cx, |_, window, cx| {
            let surface = gpui::Background::from(cx.theme().colors().editor_background);
            let scale = window.scale_factor();
            let size = window.viewport_size();
            let notice = window
                .painted_quads()
                .into_iter()
                .filter(|quad| quad.background == surface)
                .map(|quad| quad.bounds.map(|value| px(value.0 / scale)))
                .find(|bounds| {
                    bounds.top() > px(45.)
                        && bounds.size.width > size.width - px(110.)
                        && bounds.size.height > size.height * 0.6
                })
                .context("Missing diagnostics notice")?;
            let center = notice.center();
            println!("Diagnostics notice {notice:?} offset={offset}");
            anyhow::Ok(point(center.x, center.y + px(offset)))
        })??;
        cx.simulate_click(self.handle.into(), target, Modifiers::none());
        self.draw(cx)
    }

    fn reports(&self, root: &Path, narrow: bool, cx: &mut VisualTestAppContext) -> Result<()> {
        let file = ui::t("Buffer Diagnostics");
        let project = ui::t("Project Diagnostics");
        let latest = ui::t("Latest published diagnostics");
        let hidden = ui::t("No errors reported. Warnings hidden.");
        let stopped = ui::t("Diagnostics refresh stopped");
        action(self.handle, "workspace::ToggleBottomDock", cx)?;
        let notes = open(self.handle, &root.join("notes.txt"), cx)?;
        action(self.handle, "diagnostics::DeployCurrentFile", cx)?;
        self.report(
            "19a-no-report",
            file,
            ui::t("No diagnostic reports available"),
            cx,
        )?;
        self.click_notice(13., cx)?;
        let workspace = self
            .handle
            .update(cx, |multi, _, _| multi.workspace().clone())?;
        spring::wait_for(cx, 5, "Open File from diagnostics", |cx| {
            Ok(workspace
                .read(cx)
                .active_item_as::<Editor>(cx)
                .filter(|item| item == &notes))
        })?;
        let editor = open(self.handle, &root.join("availability.py"), cx)?;
        cx.read(|cx| -> Result<()> {
            let buffer = editor
                .read(cx)
                .active_buffer(cx)
                .context("Missing warning document")?;
            let snapshot = buffer.read(cx).snapshot();
            let mut entries = snapshot.diagnostic_entries_in_range(0..snapshot.len(), false);
            let warning = entries.next().context("Missing S5795 diagnostic")?;
            ensure!(matches!(
                &warning.diagnostic.code,
                Some(lsp::NumberOrString::String(rule)) if rule == "python:S5795"
            ));
            ensure!(warning.diagnostic.severity == lsp::DiagnosticSeverity::WARNING);
            Ok(())
        })?;
        for (deploy, title, frames) in [
            (
                "diagnostics::DeployCurrentFile",
                file,
                [
                    "20-file-warning",
                    "21-file-hidden",
                    "22-file-restored",
                    "22b-file-refreshing",
                    "23-file-stopped",
                    "24-file-resumed",
                ],
            ),
            (
                "diagnostics::Deploy",
                project,
                [
                    "25-project-warning",
                    "26-project-hidden",
                    "27-project-restored",
                    "27b-project-refreshing",
                    "28-project-stopped",
                    "29-project-resumed",
                ],
            ),
        ] {
            let [shown, filtered, restored, refreshing, cancelled, retried] = frames;
            action(self.handle, deploy, cx)?;
            self.report(shown, title, latest, cx)?;
            action(self.handle, "diagnostics::ToggleWarnings", cx)?;
            self.report(filtered, title, hidden, cx)?;
            if narrow {
                self.click_notice(if title == file { 27. } else { 13. }, cx)?;
            } else {
                action(self.handle, "diagnostics::ToggleWarnings", cx)?;
            }
            self.report(restored, title, latest, cx)?;
            action(self.handle, "diagnostics::ToggleDiagnosticsRefresh", cx)?;
            // Paint the in-flight controls before the debounced excerpt update can finish.
            self.redraw(cx)?;
            self.report_now(refreshing, title, ui::t("Refreshing diagnostics…"), cx)?;
            action(self.handle, "diagnostics::ToggleDiagnosticsRefresh", cx)?;
            self.report(cancelled, title, stopped, cx)?;
            if narrow {
                action(self.handle, "diagnostics::ToggleDiagnosticsRefresh", cx)?;
            } else {
                self.press("ctrl-r", cx)?;
            }
            self.report(retried, title, latest, cx)?;
        }
        if narrow {
            println!("Keys ctrl-r");
            cx.simulate_keystrokes(self.handle.into(), "ctrl-r");
            self.redraw(cx)?;
            self.report_now(
                "30-refresh-key",
                project,
                ui::t("Refreshing diagnostics…"),
                cx,
            )?;
            self.report("31-refresh-finished", project, latest, cx)?;
        }
        ensure!(cx.read(|cx| editor.read(cx).text(cx)) == WARNING);
        ensure!(fs::read_to_string(root.join("availability.py"))? == WARNING);
        Ok(())
    }

    fn visible_range(
        &self,
        path: &Path,
        text: &str,
        issues: usize,
        cx: &mut VisualTestAppContext,
    ) -> Result<()> {
        let workspace = self
            .handle
            .update(cx, |multi, _, _| multi.workspace().clone())?;
        for (row, symbol, frame) in [
            (0, "# first batch", "18-visible"),
            (55, "# last batch", "18b-scrolled"),
        ] {
            if row > 0 {
                self.press("cmd-down", cx)?;
            }
            let visible = self.editor.update(cx, |editor, cx| {
                let snapshot = editor.display_snapshot(cx);
                editor.multi_buffer_visible_range(&snapshot, cx)
            });
            println!("Viewport rows {visible:?}");
            let rows = visible.start.row..visible.end.row;
            ensure!(rows.contains(&row) && !rows.contains(&(55 - row)));
            action(self.handle, "code_quality::AnalyzeVisibleRange", cx)?;
            self.wait(cx)?;
            self.frame(frame, "Editor", text, cx)?;
            self.diagnostics(&[0, 55], cx)?;
            self.expect(PanelActivity::Completed, issues, cx)?;
            action(self.handle, "code_quality::ToggleFocus", cx)?;
            self.draw(cx)?;
            self.press("enter", cx)?;
            spring::wait_for(cx, 5, symbol, |cx| {
                let position = lsp::Position::new(row, 12);
                Ok(spring::selected(
                    workspace.read(cx),
                    path,
                    position,
                    symbol,
                    cx,
                ))
            })?;
            println!("Selected {symbol} at row {row}");
        }
        Ok(())
    }

    fn run(
        &mut self,
        root: &Path,
        viewport: &str,
        narrow: bool,
        cx: &mut VisualTestAppContext,
    ) -> Result<()> {
        self.frame("01-idle", PANEL, ORIGINAL, cx)?;
        self.expect(PanelActivity::Idle, 0, cx)?;
        if !narrow {
            action(self.handle, "code_quality::AnalyzeCurrentFile", cx)?;
            self.frame("02-running", PANEL, ORIGINAL, cx)?;
            self.expect(PanelActivity::Running, 0, cx)?;
            action(self.handle, "code_quality::CancelAnalysis", cx)?;
            self.frame("03-stopped", PANEL, ORIGINAL, cx)?;
            self.expect(PanelActivity::Stopped, 0, cx)?;
        }
        self.menu(cx)?;
        self.frame("04-scopes", "menu", ORIGINAL, cx)?;
        self.press("home down enter", cx)?;
        self.wait(cx)?;
        self.frame("05-current", PANEL, ORIGINAL, cx)?;
        self.expect(PanelActivity::Completed, 1, cx)?;
        self.diagnostics(&[0], cx)?;
        self.press("/", cx)?;
        cx.simulate_input(self.handle.into(), "no-matching-rule");
        self.frame("05b-filtered", "Editor", ORIGINAL, cx)?;
        self.expect(PanelActivity::Completed, 1, cx)?;
        if narrow {
            self.press("cmd-a backspace", cx)?;
            self.details(cx)?;
        } else {
            self.press("cmd-a backspace escape", cx)?;
            ensure!(
                self.handle.update(cx, |_, window, cx| self
                    .panel
                    .panel_focus_handle(cx)
                    .is_focused(window))?,
                "Escape did not return from search to the findings"
            );
            self.press("space", cx)?;
        }
        self.frame("06-details", PANEL, ORIGINAL, cx)?;
        self.check_selection(&root.join("check.py"), cx)?;
        self.review(cx)?;
        self.frame("07-preview", PREVIEW, ORIGINAL, cx)?;
        if !narrow {
            self.keyboard_cancel(cx)?;
            self.review(cx)?;
            self.draw(cx)?;
        }
        self.press("escape", cx)?;
        self.frame("08-cancelled", PANEL, ORIGINAL, cx)?;
        self.diagnostics(&[0], cx)?;
        self.review(cx)?;
        self.frame("09-review", PREVIEW, ORIGINAL, cx)?;
        self.press("enter", cx)?;
        self.wait(cx)?;
        self.frame("10-applied", PANEL, FIXED, cx)?;
        self.expect(PanelActivity::Completed, 0, cx)?;
        self.diagnostics(&[], cx)?;
        ensure!(fs::read_to_string(root.join("check.py"))? == ORIGINAL);
        action(self.handle, "code_quality::AnalyzeChangedFiles", cx)?;
        self.wait(cx)?;
        self.frame("11-unsaved", PANEL, FIXED, cx)?;
        self.expect(PanelActivity::Incomplete, 0, cx)?;
        if narrow {
            self.hover(142., 42., cx)?;
            self.frame("11b-coverage", PANEL, FIXED, cx)?;
            cx.simulate_click(
                self.handle.into(),
                point(px(207.), px(81.)),
                Modifiers::none(),
            );
            self.draw(cx)?;
        } else {
            action(self.handle, "code_quality::ToggleFocus", cx)?;
        }
        self.press("cmd-z", cx)?;
        self.frame("12-undo", "Editor", ORIGINAL, cx)?;
        self.check_selection(&root.join("check.py"), cx)?;
        println!("Verified original selection after one Cmd+Z");
        if !narrow {
            action(self.handle, "code_quality::AnalyzeCurrentFile", cx)?;
            self.wait(cx)?;
            self.expect(PanelActivity::Completed, 1, cx)?;
            self.diagnostics(&[0], cx)?;
            self.press("cmd-up", cx)?;
            self.press("cmd-.", cx)?;
            self.frame("13-code-actions", "showing_code_actions", ORIGINAL, cx)?;
            self.press("enter", cx)?;
            self.frame("14-editor-preview", PREVIEW, ORIGINAL, cx)?;
            // A second editor can change the document while this modal owns the keyboard.
            self.handle
                .update(cx, |_, window, cx| {
                    self.editor.update(cx, |editor, cx| {
                        editor.transact(window, cx, |editor, _, cx| {
                            let start = MultiBufferOffset(0);
                            editor.edit([(start..start, "def invalid(:\n")], cx);
                        })
                    })
                })?
                .context("Concurrent edit")?;
            let changed = format!("def invalid(:\n{ORIGINAL}");
            self.press("enter", cx)?;
            self.frame("15-expired", PREVIEW, &changed, cx)?;
            self.press("escape", cx)?;
            action(self.handle, "code_quality::AnalyzeCurrentFile", cx)?;
            self.wait(cx)?;
            self.frame("16-invalid", "Editor", &changed, cx)?;
            self.expect(PanelActivity::Failed, 0, cx)?;
            self.press("cmd-z", cx)?;
            action(self.handle, "code_quality::AnalyzeCurrentFile", cx)?;
            self.wait(cx)?;
            self.frame("17-recovered", "Editor", ORIGINAL, cx)?;
            self.expect(PanelActivity::Completed, 1, cx)?;
        }
        let shipments = root.join("shipments.py");
        self.editor = open(self.handle, &shipments, cx)?;
        self.draw(cx)?;
        let issues = if narrow { 2 } else { 3 };
        self.visible_range(&shipments, viewport, issues, cx)?;
        action(self.handle, "code_quality::AnalyzeAffectedJavaFiles", cx)?;
        self.wait(cx)?;
        self.frame("18c-unavailable", "Editor", viewport, cx)?;
        self.expect(PanelActivity::Incomplete, issues, cx)?;
        action(self.handle, "code_quality::AnalyzeWorkspace", cx)?;
        self.wait(cx)?;
        self.frame("19-workspace", "Editor", viewport, cx)?;
        self.expect(PanelActivity::Completed, 4, cx)?;
        if narrow {
            self.hover(430., 15., cx)?;
            self.frame("19b-message", "Editor", viewport, cx)?;
            cx.simulate_mouse_move(
                self.handle.into(),
                point(px(5.), px(123.)),
                None,
                Modifiers::none(),
            );
        }
        self.editor = open(self.handle, &root.join("clean.py"), cx)?;
        action(self.handle, "code_quality::AnalyzeCurrentFile", cx)?;
        self.wait(cx)?;
        self.frame("19a-clean", "Editor", CLEAN, cx)?;
        self.expect(PanelActivity::Completed, 4, cx)?;
        self.diagnostics(&[], cx)?;
        self.reports(root, narrow, cx)?;
        ensure!(fs::read_to_string(root.join("check.py"))? == ORIGINAL);
        ensure!(fs::read_to_string(shipments)? == viewport);
        println!("Verified original documents on disk");
        cx.update_window(self.handle.into(), |_, window, _| window.remove_window())?;
        cx.run_until_parked();
        Ok(())
    }
}

pub(super) fn preview(
    root: &Path,
    output: &Path,
    app_state: Arc<AppState>,
    cx: &mut VisualTestAppContext,
) -> Result<()> {
    let theme = if output.ends_with("inspection-dark") {
        "Luma Dark"
    } else {
        "Luma Light"
    };
    let locale = if ui::is_chinese() { "zh-CN" } else { "en" };
    let settings = json!({
        "theme":theme,"ui_language":locale,"load_direnv":"disabled",
        "git":{"auto_fetch":{"enabled":false}},
        "code_quality":{"automatic":false,"rules":{"python:S139":{"enabled":true}}},
        "title_bar":{"show_sign_in":false}
    });
    cx.update_global::<settings::SettingsStore, _>(|store, cx| {
        store.set_user_settings(&settings.to_string(), cx).result()
    })?;
    cx.update(|cx| -> Result<()> {
        let registry = theme::ThemeRegistry::global(cx);
        theme_settings::load_user_theme(
            &registry,
            include_bytes!("../../../../assets/themes/luma/luma.json"),
        )?;
        theme::GlobalTheme::update_theme(cx, registry.get(theme)?);
        app_state.languages.set_theme(cx.theme().clone());
        diagnostics::init(cx);
        trusted_worktrees::init(Default::default(), cx);
        cx.observe_keystrokes(|event, _, _| {
            if let Some(action) = &event.action {
                println!("Resolved {}", action.name());
            }
        })
        .detach();
        for path in [
            "keymaps/default-macos.json",
            "keymaps/specific-overrides-macos.json",
        ] {
            let mut bindings = settings::KeymapFile::load_asset_allow_partial_failure(path, cx)?;
            for binding in &mut bindings {
                binding.set_meta(settings::KeybindSource::Default.meta());
            }
            cx.bind_keys(bindings);
        }
        println!(
            "Inspection theme={theme} locale={locale} review={}",
            ui::t("Review Quick Fix")
        );
        Ok(())
    })?;
    let mut viewport = String::from("print('📦') # first batch\n");
    for number in 1..55 {
        viewport.push_str(&format!("print({number})\n"));
    }
    viewport.push_str("print('🛒') # last batch\n");
    for (mode, width, height) in [("wide", 1160., 840.), ("narrow", 520., 720.)] {
        let root = root.join(mode);
        let output = output.join(mode);
        fs::create_dir_all(&root)?;
        fs::create_dir_all(&output)?;
        fs::write(root.join("check.py"), ORIGINAL)?;
        fs::write(root.join("availability.py"), WARNING)?;
        fs::write(root.join("clean.py"), CLEAN)?;
        fs::write(root.join("notes.txt"), "Dispatch queue\n")?;
        fs::write(root.join("shipments.py"), &viewport)?;
        let project = create_project_with_worktree(&root, &app_state, cx)?;
        cx.update(|cx| -> Result<()> {
            let project = project.read(cx);
            let store = project.worktree_store();
            let tree = project
                .visible_worktrees(cx)
                .next()
                .context("Missing isolated worktree")?
                .read(cx);
            ensure!(
                tree.abs_path().as_ref() == root.as_path()
                    && project.visible_worktrees(cx).count() == 1
            );
            let id = tree.id();
            trusted_worktrees::track_worktree_trust(store.clone(), None, None, None, cx);
            TrustedWorktrees::try_get_global(cx)
                .context("Missing test trust store")?
                .update(cx, |trust, cx| {
                    trust.trust(&store, [PathTrust::Worktree(id)].into_iter().collect(), cx);
                });
            Ok(())
        })?;
        let app_state = app_state.clone();
        let handle = open_visual_window(
            cx,
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds {
                    origin: point(px(0.), px(0.)),
                    size: size(px(width), px(height)),
                })),
                focus: false,
                show: false,
                ..Default::default()
            },
            move |window, cx| {
                let workspace = cx.new(|cx| Workspace::new(None, project, app_state, window, cx));
                cx.new(|cx| MultiWorkspace::new(workspace, window, cx))
            },
        )?;
        handle.update(cx, |multi, window, cx| {
            multi.workspace().update(cx, |workspace, cx| {
                let toolbar = workspace.active_pane().read(cx).toolbar().clone();
                let indicator =
                    cx.new(|cx| diagnostics::items::DiagnosticIndicator::new(workspace, cx));
                toolbar.update(cx, |toolbar, cx| {
                    let controls = cx.new(|_| diagnostics::ToolbarControls::new());
                    toolbar.add_item(controls, window, cx);
                });
                workspace
                    .status_bar()
                    .update(cx, |bar, cx| bar.add_right_item(indicator, window, cx));
            });
        })?;
        let editor = open(handle, &root.join("check.py"), cx)?;
        let start = ORIGINAL.find(COMMENT).context("Missing trailing comment")?;
        handle.update(cx, |_, window, cx| {
            editor.update(cx, |editor, cx| {
                editor.change_selections(SelectionEffects::no_scroll(), window, cx, |selections| {
                    selections.select_ranges([
                        MultiBufferOffset(start)..MultiBufferOffset(start + COMMENT.len())
                    ]);
                });
            });
        })?;
        cx.capture_screenshot(handle.into())?;
        ensure!(cx.read(|cx| cx.theme().name.as_ref() == theme));
        action(handle, "code_quality::ToggleFocus", cx)?;
        let panel = handle.update(cx, |multi, _, cx| {
            let dock = multi.workspace().read(cx).bottom_dock().clone();
            let panel = dock
                .read(cx)
                .visible_panel()
                .filter(|panel| panel.persistent_name() == PANEL)
                .cloned()
                .context("Missing Code Quality panel")?;
            dock.update(cx, |dock, cx| {
                dock.set_panel_size_state(
                    panel.as_ref(),
                    PanelSizeState {
                        size: Some(px(HEIGHT)),
                        flex: None,
                    },
                    cx,
                )
            });
            anyhow::Ok(panel)
        })??;
        Preview {
            handle,
            panel,
            editor,
            output: &output,
        }
        .run(&root, &viewport, mode == "narrow", cx)?;
    }
    Ok(())
}
