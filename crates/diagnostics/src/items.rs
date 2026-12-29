use editor::{Editor, MultiBufferOffset};
use gpui::{
    App, Context, Entity, EventEmitter, IntoElement, ParentElement, Render, Styled, Subscription,
    Task, WeakEntity, Window,
};
use language::Diagnostic;
use project::project_settings::{GoToDiagnosticSeverityFilter, ProjectSettings};
use settings::Settings;
use ui::{Button, ButtonLike, Color, Tooltip, h_flex, prelude::*};
use util::ResultExt;
use workspace::{HideStatusItem, StatusItemView, ToolbarItemEvent, Workspace, item::ItemHandle};

use crate::{
    DIAGNOSTICS_SUMMARY_UPDATE_DEBOUNCE, DIAGNOSTICS_UPDATE_DEBOUNCE, Deploy, DiagnosticStatus,
    ExcerptRefresh, IncludeWarnings, ProjectDiagnosticsEditor, published_summary,
};

/// The status bar item that displays diagnostic counts.
pub struct DiagnosticIndicator {
    summary: Option<project::DiagnosticSummary>,
    workspace: WeakEntity<Workspace>,
    current_diagnostic: Option<Diagnostic>,
    active_editor: Option<WeakEntity<Editor>>,
    _observe_active_editor: Option<Subscription>,

    diagnostics_update: Option<(Option<Diagnostic>, Task<()>)>,
    diagnostic_summary_update: Task<()>,
}

impl Render for DiagnosticIndicator {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        crate::measure_in_tests("status-project-diagnostics", self.indicator(cx))
    }
}

impl DiagnosticIndicator {
    fn indicator(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let indicator = h_flex()
            .debug_selector(|| "status-project-diagnostics".into())
            .gap_2()
            .min_w_0()
            .max_w(rems(17.))
            .overflow_x_hidden();
        if !ProjectSettings::get_global(cx).diagnostics.button {
            return indicator.hidden();
        }

        let Some(workspace) = self.workspace.upgrade() else {
            return indicator.hidden();
        };
        let report = DiagnosticStatus::project(
            workspace.read(cx).project().read(cx),
            self.summary,
            true,
            &ExcerptRefresh::Idle,
            cx,
        );
        let diagnostic_indicator = report.indicator(Color::Default, true);

        let status = if let Some(diagnostic) = &self.current_diagnostic {
            let message = diagnostic.message.as_shared_string().clone();
            let preview = message
                .split_once('\n')
                .map_or_else(|| message.clone(), |(first, _)| format!("{first}…").into());
            let diagnostics_already_active = self.any_active_diagnostics(cx);
            let tooltip = if !diagnostics_already_active {
                ui::t("Expand Diagnostics")
            } else {
                ui::t("Next Diagnostic")
            };
            Some(crate::measure_in_tests(
                "status-diagnostic-message",
                div().min_w_0().flex_shrink(1.).child(
                    Button::new("diagnostic_message", preview)
                        .full_width()
                        .aria_label(message.clone())
                        .aria_description(tooltip)
                        .label_size(LabelSize::Small)
                        .truncate(true)
                        .tab_index(0isize)
                        .tooltip(move |_window, cx| {
                            Tooltip::with_meta(
                                tooltip,
                                Some(&editor::actions::GoToDiagnostic::default()),
                                message.clone(),
                                cx,
                            )
                        })
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.go_to_next_diagnostic(window, cx)
                        })),
                ),
            ))
        } else {
            None
        };

        let diagnostics_label = report.description(ui::t("Project Diagnostics"));

        indicator
            .child(
                ButtonLike::new("diagnostic-indicator")
                    .child(diagnostic_indicator)
                    .tab_index(0isize)
                    .aria_label(diagnostics_label.clone())
                    .tooltip(move |_window, cx| {
                        Tooltip::for_action(diagnostics_label.clone(), &Deploy, cx)
                    })
                    .on_click(cx.listener(|this, _, window, cx| {
                        if let Some(workspace) = this.workspace.upgrade() {
                            if this.summary.is_some_and(|summary| {
                                summary.error_count == 0 && summary.warning_count > 0
                            }) {
                                cx.update_default_global(
                                    |show_warnings: &mut IncludeWarnings, _| show_warnings.0 = true,
                                );
                            }
                            workspace.update(cx, |workspace, cx| {
                                ProjectDiagnosticsEditor::deploy(
                                    workspace,
                                    &Default::default(),
                                    window,
                                    cx,
                                )
                            })
                        }
                    })),
            )
            .children(status)
    }

    pub fn new(workspace: &Workspace, cx: &mut Context<Self>) -> Self {
        let project = workspace.project();
        cx.subscribe(project, |this, project, event, cx| match event {
            project::Event::DiskBasedDiagnosticsStarted { .. } => {
                cx.notify();
            }

            project::Event::DiskBasedDiagnosticsFinished { .. }
            | project::Event::LanguageServerRemoved(_) => {
                this.summary = published_summary(project.read(cx), cx);
                cx.notify();
            }

            project::Event::DiagnosticsUpdated { .. } => {
                this.diagnostic_summary_update = cx.spawn(async move |this, cx| {
                    cx.background_executor()
                        .timer(DIAGNOSTICS_SUMMARY_UPDATE_DEBOUNCE)
                        .await;
                    this.update(cx, |this, cx| {
                        this.summary = published_summary(project.read(cx), cx);
                        cx.notify();
                    })
                    .log_err();
                });
            }

            _ => {}
        })
        .detach();

        Self {
            summary: published_summary(project.read(cx), cx),
            active_editor: None,
            workspace: workspace.weak_handle(),
            current_diagnostic: None,
            _observe_active_editor: None,
            diagnostics_update: None,
            diagnostic_summary_update: Task::ready(()),
        }
    }

    fn any_active_diagnostics(&self, cx: &mut Context<Self>) -> bool {
        if let Some(editor) = self.active_editor.as_ref().and_then(|e| e.upgrade()) {
            editor.read(cx).any_active_diagnostics()
        } else {
            false
        }
    }

    fn go_to_next_diagnostic(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(editor) = self.active_editor.as_ref().and_then(|e| e.upgrade()) {
            editor.update(cx, |editor, cx| {
                editor.go_to_diagnostic_at_cursor(
                    editor::Direction::Next,
                    GoToDiagnosticSeverityFilter::default(),
                    window,
                    cx,
                );
            })
        }
    }

    fn update(&mut self, editor: Entity<Editor>, window: &mut Window, cx: &mut Context<Self>) {
        let (buffer, cursor_position) = editor.update(cx, |editor, cx| {
            let buffer = editor.buffer().read(cx).snapshot(cx);
            let cursor_position = editor
                .selections
                .newest::<MultiBufferOffset>(&editor.display_snapshot(cx))
                .head();
            (buffer, cursor_position)
        });
        let new_diagnostic = buffer
            .diagnostics_in_range::<MultiBufferOffset>(cursor_position..cursor_position)
            .filter(|entry| !entry.range.is_empty())
            .min_by_key(|entry| {
                (
                    entry.diagnostic.severity,
                    entry.range.end - entry.range.start,
                )
            })
            .map(|entry| entry.diagnostic);
        // Repainting the editor can notify us more frequently than the debounce.
        // Only a different target should restart the timer, including a pending clear.
        if new_diagnostic == self.current_diagnostic.as_ref() {
            self.diagnostics_update = None;
            return;
        }
        if self
            .diagnostics_update
            .as_ref()
            .is_some_and(|(pending, _)| pending.as_ref() == new_diagnostic)
        {
            return;
        }
        let task = cx.spawn_in(window, async move |indicator, cx| {
            cx.background_executor()
                .timer(DIAGNOSTICS_UPDATE_DEBOUNCE)
                .await;
            indicator
                .update(cx, |indicator, cx| {
                    if let Some((diagnostic, _)) = indicator.diagnostics_update.take() {
                        indicator.current_diagnostic = diagnostic;
                        cx.notify();
                    }
                })
                .log_err();
        });
        self.diagnostics_update = Some((new_diagnostic.cloned(), task));
    }
}

impl EventEmitter<ToolbarItemEvent> for DiagnosticIndicator {}

impl StatusItemView for DiagnosticIndicator {
    fn set_active_pane_item(
        &mut self,
        active_pane_item: Option<&dyn ItemHandle>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(editor) = active_pane_item.and_then(|item| item.downcast::<Editor>()) {
            if self.active_editor.as_ref() != Some(&editor.downgrade()) {
                self.diagnostics_update = None;
                self.current_diagnostic = None;
                self.active_editor = Some(editor.downgrade());
                self._observe_active_editor = Some(cx.observe_in(&editor, window, Self::update));
            }
            self.update(editor, window, cx);
        } else {
            self.active_editor = None;
            self.diagnostics_update = None;
            self.current_diagnostic = None;
            self._observe_active_editor = active_pane_item
                .and_then(|item| item.downcast::<ProjectDiagnosticsEditor>())
                .map(|view| {
                    // A manual refresh can reveal hint-only reports without
                    // generating a project error/warning summary event.
                    self.summary = view.read(cx).summary;
                    cx.observe(&view, |this, view, cx| {
                        let summary = view.read(cx).summary;
                        if this.summary != summary {
                            this.summary = summary;
                            cx.notify();
                        }
                    })
                });
        }
        cx.notify();
    }

    fn hide_setting(&self, _: &App) -> Option<HideStatusItem> {
        Some(HideStatusItem::new(|settings| {
            settings.diagnostics.get_or_insert_default().button = Some(false);
        }))
    }
}
