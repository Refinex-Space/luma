use super::*;
use agent::{WorkPhase, WorkPlan, WorkStepState};
use gpui::DismissEvent;
use workspace::ModalView;

#[derive(Clone, Copy, PartialEq)]
enum StepAction {
    Edit,
    Verify,
    Revise,
}

struct StepDialog {
    view: WeakEntity<ThreadView>,
    native: Entity<agent::Thread>,
    snapshot: WorkPlan,
    index: usize,
    action: StepAction,
    editor: Entity<Editor>,
    dependencies: Vec<usize>,
    validation: Option<String>,
    error: Option<&'static str>,
}

impl ModalView for StepDialog {}
impl EventEmitter<DismissEvent> for StepDialog {}
impl Focusable for StepDialog {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.editor.focus_handle(cx)
    }
}

impl StepDialog {
    fn confirm(&mut self, cx: &mut Context<Self>) {
        let value = self.editor.read(cx).text(cx);
        let value = value.trim();
        let limit = if self.action == StepAction::Edit {
            300
        } else {
            2048
        };
        if value.is_empty() || value.chars().count() > limit {
            self.error = Some(if self.action == StepAction::Edit {
                ui::t("Enter a step of up to 300 characters.")
            } else {
                ui::t("Enter a note of up to 2048 characters.")
            });
            cx.notify();
            return;
        }

        let Some(view) = self.view.upgrade() else {
            cx.emit(DismissEvent);
            return;
        };
        let view = view.read(cx);
        if view.as_native_thread(cx).as_ref() != Some(&self.native)
            || !view.can_run_work_action(cx)
            || self.native.read(cx).work_plan() != Some(&self.snapshot)
        {
            self.error = Some(ui::t("Plan changed. Review it again."));
            cx.notify();
            return;
        }
        let verified = self.action == StepAction::Verify;
        let attempt = self.snapshot.step_execution(self.index);
        let mut text = value.to_owned();
        if verified
            && let Some((batch, session)) = attempt
            && let Some(validation) = &self.validation
        {
            if view.verification_evidence(batch, session, cx).as_ref() != Some(validation) {
                self.error = Some(ui::t("Verification expired. Review the latest result."));
                cx.notify();
                return;
            }
            text.push('\n');
            text.push_str(validation);
        }
        let success = self.native.update(cx, |thread, cx| match self.action {
            StepAction::Edit => {
                thread.edit_work_step(self.index, text, self.dependencies.clone(), cx)
            }
            StepAction::Verify | StepAction::Revise => {
                let Some((batch, _)) = attempt else {
                    return false;
                };
                if verified {
                    thread.verify_work_step(self.index, batch, text, cx)
                } else {
                    thread.revise_unfinished_step(self.index, batch, text, cx)
                }
            }
        });
        if success {
            cx.emit(DismissEvent);
        } else {
            self.error = Some(if self.action == StepAction::Edit {
                ui::t("Steps cannot depend on each other in a cycle.")
            } else {
                ui::t("Check the prerequisites and note length.")
            });
            cx.notify();
        }
    }
}

impl Render for StepDialog {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (title, placeholder, submit) = match self.action {
            StepAction::Edit => (ui::t("Plan step"), ui::t("Task"), ui::t("Save")),
            StepAction::Verify => (
                ui::t("Verify step"),
                ui::t("What did you check?"),
                ui::t("Mark verified"),
            ),
            StepAction::Revise => (
                ui::t("Review changes before retrying"),
                ui::t("Unfinished work only"),
                ui::t("Save"),
            ),
        };
        v_flex()
            .elevation_3(cx)
            .w(rems(31.))
            .max_w(relative(0.92))
            .p_3()
            .gap_2()
            .key_context("WorkStepDialog")
            .on_action(cx.listener(|_, _: &menu::Cancel, _, cx| cx.emit(DismissEvent)))
            .on_action(cx.listener(|this, _: &menu::Confirm, _, cx| this.confirm(cx)))
            .on_mouse_down_out(cx.listener(|_, _, _, cx| cx.emit(DismissEvent)))
            .child(
                Label::new(format!("{} · {}", title, self.index + 1))
                    .weight(gpui::FontWeight::MEDIUM),
            )
            .when(self.action != StepAction::Edit, |dialog| {
                dialog.when_some(self.snapshot.steps.get(self.index), |dialog, title| {
                    dialog.child(Label::new(title.clone()).size(LabelSize::Small))
                })
            })
            .when_some(self.validation.clone(), |dialog, validation| {
                dialog.child(
                    Label::new(validation)
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                )
            })
            .child(
                Label::new(placeholder)
                    .size(LabelSize::Small)
                    .color(Color::Muted),
            )
            .child(
                div()
                    .px_2()
                    .py_1()
                    .rounded_md()
                    .border_1()
                    .border_color(cx.theme().colors().border)
                    .bg(cx.theme().colors().editor_background)
                    .child(self.editor.clone()),
            )
            .when(
                self.action == StepAction::Edit && !self.snapshot.steps.is_empty(),
                |dialog| {
                    dialog
                        .child(
                            Label::new(ui::t("Depends on"))
                                .size(LabelSize::Small)
                                .color(Color::Muted),
                        )
                        .child(
                            v_flex()
                                .id("work-dependencies")
                                .max_h(rems(12.))
                                .overflow_y_scroll()
                                .gap_1()
                                .children(
                                    self.snapshot
                                        .steps
                                        .iter()
                                        .enumerate()
                                        .filter(|(index, _)| *index != self.index)
                                        .map(|(index, title)| {
                                            Checkbox::new(
                                                ("work-dependency", index),
                                                if self.dependencies.contains(&index) {
                                                    ToggleState::Selected
                                                } else {
                                                    ToggleState::Unselected
                                                },
                                            )
                                            .label(format!("{}. {title}", index + 1))
                                            .label_size(LabelSize::Small)
                                            .on_click(
                                                cx.listener(
                                                    move |this, state: &ToggleState, _, cx| {
                                                        if *state == ToggleState::Selected {
                                                            this.dependencies.push(index);
                                                        } else {
                                                            this.dependencies.retain(|required| {
                                                                *required != index
                                                            });
                                                        }
                                                        cx.notify();
                                                    },
                                                ),
                                            )
                                        }),
                                ),
                        )
                },
            )
            .when_some(self.error, |dialog, error| {
                dialog.child(Label::new(error).size(LabelSize::Small).color(Color::Error))
            })
            .child(
                h_flex()
                    .justify_end()
                    .gap_2()
                    .child(
                        Button::new("step-cancel", ui::t("Cancel"))
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(DismissEvent))),
                    )
                    .child(
                        Button::new("step-confirm", submit)
                            .style(ButtonStyle::Filled)
                            .on_click(cx.listener(|this, _, _, cx| this.confirm(cx))),
                    ),
            )
    }
}

impl ThreadView {
    fn open_step_dialog(
        &mut self,
        index: usize,
        action: StepAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.can_run_work_action(cx) {
            return;
        }
        let Some(native) = self.as_native_thread(cx) else {
            return;
        };
        let Some(snapshot) = native.read(cx).work_plan().cloned() else {
            return;
        };
        let validation = snapshot.step_execution(index).and_then(|(batch, session)| {
            if action == StepAction::Verify {
                self.verification_evidence(batch, session, cx)
            } else {
                None
            }
        });
        let dependencies = if index == snapshot.steps.len() {
            index.checked_sub(1).into_iter().collect()
        } else {
            snapshot.dependencies(index).to_vec()
        };
        let view = cx.weak_entity();
        self.show_work_steps = true;
        self.workspace
            .update(cx, |workspace, cx| {
                workspace.toggle_modal(window, cx, |window, cx| {
                    let editor = cx.new(|cx| {
                        let mut editor = Editor::single_line(window, cx);
                        if action == StepAction::Edit
                            && let Some(step) = snapshot.steps.get(index)
                        {
                            editor.set_text(step.clone(), window, cx);
                        }
                        editor
                    });
                    StepDialog {
                        view,
                        native,
                        snapshot,
                        index,
                        action,
                        editor,
                        dependencies,
                        validation,
                        error: None,
                    }
                })
            })
            .log_err();
        cx.notify();
    }

    fn run_approved_plan(
        &mut self,
        snapshot: &WorkPlan,
        renew_budget: bool,
        cx: &mut Context<Self>,
    ) {
        if !self.can_run_work_action(cx) || !self.message_editor.read(cx).is_empty(cx) {
            return;
        }
        let Some(connection) = self.as_native_connection(cx) else {
            return;
        };
        let task = match connection.execute_plan_batch(&self.thread, snapshot, renew_budget, cx) {
            Ok(task) => task,
            Err(error) => {
                self.handle_thread_error(error, cx);
                return;
            }
        };
        self.show_work_steps = true;
        self.thread_error.take();
        let parent = self.thread.downgrade();
        cx.spawn(async move |this, cx| {
            if let Err(error) = task.await {
                this.update(cx, |this, cx| {
                    if parent == this.thread {
                        this.handle_thread_error(error, cx);
                    }
                })
                .log_err();
            }
        })
        .detach();
        cx.notify();
    }

    fn render_work_step(
        &self,
        index: usize,
        title: &str,
        plan: &WorkPlan,
        idle: bool,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let state = plan.step_state(index);
        let (label, color) = step_label(state);
        let dependencies = plan
            .dependencies(index)
            .iter()
            .map(|index| index + 1)
            .join(", ");
        let review =
            idle && matches!(
                state,
                WorkStepState::Review | WorkStepState::Failed | WorkStepState::Unknown
            ) && plan
                .dependencies(index)
                .iter()
                .all(|required| plan.step_state(*required) == WorkStepState::Verified);
        v_flex()
            .w_full()
            .min_w_0()
            .rounded_lg()
            .bg(cx.theme().colors().surface_background)
            .p_2()
            .gap_1()
            .child(
                h_flex()
                    .gap_1()
                    .items_start()
                    .child(
                        h_flex()
                            .flex_none()
                            .justify_center()
                            .rounded_full()
                            .size_5()
                            .bg(color.color(cx).opacity(0.12))
                            .child(
                                Label::new((index + 1).to_string())
                                    .size(LabelSize::Small)
                                    .color(color),
                            ),
                    )
                    .child(
                        div().flex_1().min_w_0().child(
                            Label::new(title.to_owned())
                                .size(LabelSize::Small)
                                .weight(gpui::FontWeight::MEDIUM),
                        ),
                    )
                    .when(idle && plan.phase == WorkPhase::Planning, |row| {
                        row.child(
                            IconButton::new(("edit-step", index), IconName::Pencil)
                                .icon_size(IconSize::Small)
                                .tooltip(Tooltip::text(ui::t("Edit step and dependencies")))
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.open_step_dialog(index, StepAction::Edit, window, cx)
                                })),
                        )
                        .child(
                            IconButton::new(("remove-step", index), IconName::Trash)
                                .icon_size(IconSize::Small)
                                .tooltip(Tooltip::text(ui::t("Remove step")))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if this.can_run_work_action(cx)
                                        && let Some(thread) = this.as_native_thread(cx)
                                    {
                                        thread.update(cx, |thread, cx| {
                                            thread.remove_work_step(index, cx)
                                        });
                                    }
                                })),
                        )
                    }),
            )
            .child(
                h_flex()
                    .flex_wrap()
                    .gap_1p5()
                    .child(Label::new(label).color(color).size(LabelSize::Small))
                    .when(!dependencies.is_empty(), |row| {
                        row.child(
                            Label::new(format!("{} · {dependencies}", ui::t("Depends on")))
                                .size(LabelSize::Small)
                                .color(Color::Muted),
                        )
                    })
                    .when(review, |row| {
                        row.child(div().flex_1())
                            .child(
                                Button::new(("revise-step", index), ui::t("Revise"))
                                    .label_size(LabelSize::Small)
                                    .tooltip(Tooltip::text(ui::t("Review changes before retrying")))
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.open_step_dialog(index, StepAction::Revise, window, cx)
                                    })),
                            )
                            .child(
                                Button::new(("verify-step", index), ui::t("Verify"))
                                    .label_size(LabelSize::Small)
                                    .style(ButtonStyle::Tinted(TintColor::Accent))
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.open_step_dialog(index, StepAction::Verify, window, cx)
                                    })),
                            )
                    }),
            )
            .when_some(plan.remaining(index), |row, text| {
                row.child(
                    Label::new(format!("{} · {text}", ui::t("Unfinished work only")))
                        .size(LabelSize::Small),
                )
            })
            .when_some(plan.evidence(index), |row, text| {
                row.child(
                    Label::new(format!("{} · {text}", ui::t("User verification")))
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                )
            })
            .when(plan.step_execution(index).is_some(), |row| {
                row.child(
                    h_flex().flex_wrap().gap_1().children(
                        plan.step_history(index)
                            .enumerate()
                            .filter(|(_, (_, session, _))| !session.is_empty())
                            .map(|(number, (batch, session, state))| {
                                let session = acp_v2::SessionId::new(session.to_owned());
                                let short_batch = batch.chars().take(8).collect::<String>();
                                let tooltip = format!(
                                    "{} · {}\n{batch}\n{session}",
                                    ui::t("Open subagent"),
                                    step_label(state).0
                                );
                                Button::new(format!("work-step-{index}-{number}"), short_batch)
                                    .label_size(LabelSize::Small)
                                    .start_icon(
                                        Icon::new(IconName::ArrowUpRight)
                                            .size(IconSize::XSmall)
                                            .color(step_label(state).1),
                                    )
                                    .tooltip(Tooltip::text(tooltip))
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        let parent = this.thread.read(cx).session_id().clone();
                                        this.server_view
                                            .update(cx, |server, cx| {
                                                if server.thread_view(&session).is_some() {
                                                    server.navigate_to_thread(
                                                        session.clone(),
                                                        window,
                                                        cx,
                                                    );
                                                } else {
                                                    server.load_subagent_session(
                                                        session.clone(),
                                                        parent,
                                                        cx,
                                                    );
                                                }
                                            })
                                            .log_err();
                                    }))
                            }),
                    ),
                )
            })
    }

    pub(in crate::conversation_view::thread_view) fn render_work_plan(
        &self,
        cx: &Context<Self>,
    ) -> Option<AnyElement> {
        let native = self.as_native_thread(cx)?;
        let thread = native.read(cx);
        let plan = thread.work_plan()?;
        let title = match plan.phase {
            WorkPhase::Planning if plan.persistent => ui::t("Goal · Read-only"),
            WorkPhase::Planning => ui::t("Plan · Read-only"),
            WorkPhase::Running => ui::t("Executing plan"),
            WorkPhase::Paused => ui::t("Paused"),
            WorkPhase::Review if plan.completed() => ui::t("Verified by you"),
            WorkPhase::Review => ui::t("Awaiting verification"),
        };
        let idle = self.can_run_work_action(cx);
        let ready = plan.ready_steps();
        let supported = ready.is_empty() || thread.can_delegate_plan(cx);
        let renew_budget = thread.plan_budget_exhausted();
        let label = if renew_budget {
            ui::t("Renew budget and run")
        } else if plan.phase == WorkPhase::Planning {
            ui::t("Approve and run")
        } else {
            ui::t("Continue")
        };
        let hint = if plan.objective.is_empty() {
            ui::t("Describe the task below to draft a plan.")
        } else if !supported {
            ui::t("Subagents unavailable for this plan")
        } else if renew_budget && !ready.is_empty() {
            ui::t("Goal budget reached. Review progress before resuming.")
        } else if ready.len() > 1 {
            ui::t("Parallel steps share this workspace. Check for overlapping changes.")
        } else {
            &plan.objective
        };
        Some(
            v_flex()
                .id("work-plan")
                .debug_selector(|| "work-plan".into())
                .border_1()
                .rounded_xl()
                .bg(cx.theme().colors().elevated_surface_background)
                .border_color(cx.theme().colors().border_variant)
                .mx_2()
                .when(self.in_agent_workspace(cx), |panel| panel.mx_5())
                .p_3()
                .gap_2()
                .min_h_0()
                .max_h(relative(0.42))
                .overflow_y_scroll()
                .child(
                    h_flex()
                        .gap_1()
                        .flex_wrap()
                        .child(
                            Icon::new(IconName::AgentTask)
                                .size(IconSize::Small)
                                .color(Color::Accent),
                        )
                        .child(Label::new(title).weight(gpui::FontWeight::MEDIUM))
                        .child(div().flex_1())
                        .when(plan.phase == WorkPhase::Running, |row| {
                            row.child(
                                Button::new("pause-goal", ui::t("Pause"))
                                    .label_size(LabelSize::Small)
                                    .on_click(
                                        cx.listener(|this, _, _, cx| this.cancel_generation(cx)),
                                    ),
                            )
                        })
                        .when(!ready.is_empty(), |row| {
                            let snapshot = plan.clone();
                            row.child(
                                Button::new(
                                    "execute-plan",
                                    format!(
                                        "{label} · {}",
                                        ready.iter().map(|index| index + 1).join(", ")
                                    ),
                                )
                                .label_size(LabelSize::Small)
                                .style(ButtonStyle::Tinted(TintColor::Accent))
                                .disabled(
                                    !idle
                                        || !supported
                                        || !self.message_editor.read(cx).is_empty(cx),
                                )
                                .on_click(cx.listener(
                                    move |this, _, _, cx| {
                                        this.run_approved_plan(&snapshot, renew_budget, cx)
                                    },
                                )),
                            )
                        })
                        .when(idle, |row| {
                            row.child(
                                IconButton::new("clear-plan", IconName::Close)
                                    .icon_size(IconSize::Small)
                                    .tooltip(Tooltip::text(ui::t("Clear plan and leave this mode")))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        if this.can_run_work_action(cx)
                                            && let Some(native) = this.as_native_thread(cx)
                                        {
                                            native.update(cx, |thread, cx| thread.clear_plan(cx));
                                            this.show_work_steps = false;
                                            cx.notify();
                                        }
                                    })),
                            )
                        }),
                )
                .when(!plan.steps.is_empty(), |panel| {
                    panel.child(
                        div()
                            .w_full()
                            .h_1()
                            .rounded_full()
                            .bg(cx.theme().colors().border_variant)
                            .child(
                                div()
                                    .h_full()
                                    .rounded_full()
                                    .bg(cx.theme().status().success)
                                    .w(relative(
                                        plan.verified_count() as f32 / plan.steps.len() as f32,
                                    )),
                            ),
                    )
                })
                .child(
                    Label::new(hint.to_owned())
                        .size(LabelSize::Small)
                        .when(supported && ready.len() <= 1 && !renew_budget, |label| {
                            label.truncate()
                        })
                        .color(if supported && ready.len() <= 1 {
                            Color::Muted
                        } else {
                            Color::Warning
                        }),
                )
                .when(!plan.objective.is_empty(), |panel| {
                    panel.child(
                        h_flex()
                            .gap_1()
                            .flex_wrap()
                            .child(
                                Button::new(
                                    "work-steps",
                                    format!(
                                        "{} {}/{}",
                                        ui::t("Steps"),
                                        plan.verified_count(),
                                        plan.steps.len()
                                    ),
                                )
                                .label_size(LabelSize::Small)
                                .start_icon(
                                    Icon::new(if self.show_work_steps {
                                        IconName::ChevronDown
                                    } else {
                                        IconName::ChevronRight
                                    })
                                    .size(IconSize::Small),
                                )
                                .on_click(cx.listener(
                                    |this, _, _, cx| {
                                        this.show_work_steps = !this.show_work_steps;
                                        cx.notify();
                                    },
                                )),
                            )
                            .when(
                                idle && plan.phase == WorkPhase::Planning
                                    && plan.steps.len() < WorkPlan::MAX_STEPS,
                                |row| {
                                    let index = plan.steps.len();
                                    row.child(
                                        IconButton::new("add-step", IconName::Plus)
                                            .tooltip(Tooltip::text(ui::t("Add step")))
                                            .icon_size(IconSize::Small)
                                            .on_click(cx.listener(move |this, _, window, cx| {
                                                this.open_step_dialog(
                                                    index,
                                                    StepAction::Edit,
                                                    window,
                                                    cx,
                                                )
                                            })),
                                    )
                                },
                            )
                            .child(div().flex_1())
                            .child(
                                Label::new(format!(
                                    "{} / {} · {}",
                                    plan.requests,
                                    WorkPlan::REQUEST_LIMIT,
                                    ui::t("250k tokens · 30 min")
                                ))
                                .size(LabelSize::Small)
                                .color(Color::Muted),
                            ),
                    )
                })
                .when(self.show_work_steps, |panel| {
                    panel.children(
                        plan.steps.iter().enumerate().map(|(index, title)| {
                            self.render_work_step(index, title, plan, idle, cx)
                        }),
                    )
                })
                .into_any_element(),
        )
    }
}

fn step_label(state: WorkStepState) -> (&'static str, Color) {
    match state {
        WorkStepState::Blocked => (ui::t("Blocked"), Color::Muted),
        WorkStepState::Ready => (ui::t("Ready"), Color::Accent),
        WorkStepState::Running => (ui::t("Running"), Color::Accent),
        WorkStepState::Review => (ui::t("Awaiting verification"), Color::Warning),
        WorkStepState::Unknown => (ui::t("Result unknown"), Color::Warning),
        WorkStepState::Failed => (ui::t("Failed"), Color::Error),
        WorkStepState::Verified => (ui::t("Verified by you"), Color::Success),
    }
}
