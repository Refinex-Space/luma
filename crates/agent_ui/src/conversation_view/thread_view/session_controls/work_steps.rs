use super::*;
use db::kvp::KeyValueStore;
use gpui::DismissEvent;
use serde::{Deserialize, Serialize};
use workspace::ModalView;

const NAMESPACE: &str = "agent_workbench_plans_v1";
const MAX_STEPS: usize = 32;
const MAX_TITLE: usize = 300;
const MAX_NOTE: usize = 2048;

// Pending writes also cover a view closed and immediately reopened, including
// a deletion that arrives while an older revision is still being written.
#[derive(Default)]
struct PendingPlans(HashMap<ThreadId, Option<String>>);

impl gpui::Global for PendingPlans {}

fn read_plan(id: ThreadId, cx: &App) -> Result<Option<String>> {
    if let Some(value) = cx
        .try_global::<PendingPlans>()
        .and_then(|plans| plans.0.get(&id))
    {
        return Ok(value.clone());
    }
    KeyValueStore::global(cx)
        .scoped(NAMESPACE)
        .read(&id.to_key_string())
}

pub(crate) fn has_work_plan(id: ThreadId, cx: &App) -> bool {
    !matches!(read_plan(id, cx), Ok(None))
}

pub(crate) fn forget_work_plan(id: ThreadId, cx: &mut App) {
    persist_plan(id, None, None, cx);
}

fn persist_plan(
    id: ThreadId,
    value: Option<String>,
    view: Option<WeakEntity<ThreadView>>,
    cx: &mut App,
) {
    if !cx.has_global::<PendingPlans>() {
        cx.set_global(PendingPlans::default());
    }
    if cx
        .global_mut::<PendingPlans>()
        .0
        .insert(id, value.clone())
        .is_some()
    {
        return;
    }
    let store = KeyValueStore::global(cx);
    cx.spawn(async move |cx| {
        let mut value = value;
        loop {
            let scope = store.scoped(NAMESPACE);
            let result = match &value {
                Some(data) => scope.write(id.to_key_string(),data.clone()).await,
                None => scope.delete(id.to_key_string()).await,
            };
            let next = cx.update(|cx| {
                let pending = &mut cx.global_mut::<PendingPlans>().0;
                if let Some(new) = pending.get(&id) && *new != value {
                    return Some(new.clone());
                }
                pending.remove(&id);
                if let Err(error) = result {
                    log::error!("Failed to save workbench plan: {error}");
                    if let Some(owner) = view.as_ref().and_then(|view| view.upgrade()) {
                        owner.update(cx, |owner, cx| {
                            owner.handle_thread_error(anyhow!("{}",ui::t("Could not save this plan. Keep the conversation open and try again.")),cx);
                        });
                    }
                }
                None
            });
            let Some(new) = next else { break; };
            value = new;
        }
    }).detach();
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Step {
    id: uuid::Uuid,
    title: String,
    dependencies: Vec<usize>,
    remaining: Option<String>,
    evidence: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct WorkPlan {
    agent: String,
    folders: Vec<PathBuf>,
    goal: bool,
    objective: String,
    steps: Vec<Step>,
}

impl WorkPlan {
    fn valid(&self) -> bool {
        if self.steps.len() > MAX_STEPS || self.objective.chars().count() > MAX_TITLE {
            return false;
        }
        let mut ids = HashSet::default();
        if self.steps.iter().any(|step| {
            !ids.insert(step.id)
                || step.title.trim().is_empty()
                || step.title.chars().count() > MAX_TITLE
                || step.dependencies.len() > self.steps.len()
                || [&step.evidence, &step.remaining]
                    .into_iter()
                    .flatten()
                    .any(|note| note.trim().is_empty() || note.chars().count() > MAX_NOTE)
        }) {
            return false;
        }
        // A dependency must already be resolved before including the step in
        // the ordering. A cycle, self-reference or missing index cannot advance.
        let mut resolved = HashSet::default();
        while resolved.len() < self.steps.len() {
            let before = resolved.len();
            for (index, step) in self.steps.iter().enumerate() {
                if step
                    .dependencies
                    .iter()
                    .all(|required| resolved.contains(required))
                {
                    resolved.insert(index);
                }
            }
            if resolved.len() == before {
                return false;
            }
        }
        self.steps
            .iter()
            .all(|step| step.evidence.is_none() || self.prerequisites_met(step))
    }

    fn prerequisites_met(&self, step: &Step) -> bool {
        step.dependencies.iter().all(|index| {
            self.steps
                .get(*index)
                .is_some_and(|required| required.evidence.is_some())
        })
    }

    fn verified_count(&self) -> usize {
        self.steps
            .iter()
            .filter(|step| step.evidence.is_some())
            .count()
    }

    fn apply(
        &mut self,
        action: StepAction,
        index: usize,
        value: String,
        dependencies: Vec<usize>,
    ) -> bool {
        if value.trim().is_empty() {
            return false;
        }
        match action {
            StepAction::Objective => self.objective = value,
            StepAction::Edit => {
                let step = Step {
                    id: uuid::Uuid::new_v4(),
                    title: value,
                    dependencies,
                    remaining: None,
                    evidence: None,
                };
                if index == self.steps.len() {
                    self.steps.push(step);
                } else if let Some(existing) = self.steps.get_mut(index)
                    && existing.evidence.is_none()
                {
                    *existing = Step {
                        remaining: existing.remaining.take(),
                        ..step
                    };
                } else {
                    return false;
                }
            }
            StepAction::Verify | StepAction::Revise => {
                if !self
                    .steps
                    .get(index)
                    .is_some_and(|step| step.evidence.is_none() && self.prerequisites_met(step))
                {
                    return false;
                }
                let Some(step) = self.steps.get_mut(index) else {
                    return false;
                };
                if action == StepAction::Verify {
                    step.evidence = Some(value);
                    step.remaining = None;
                } else {
                    step.remaining = Some(value);
                    step.id = uuid::Uuid::new_v4();
                }
            }
        }
        self.valid()
    }

    fn remove(&mut self, index: usize) -> bool {
        if !self
            .steps
            .get(index)
            .is_some_and(|step| step.evidence.is_none())
        {
            return false;
        }
        self.steps.remove(index);
        for step in &mut self.steps {
            step.dependencies.retain(|dependency| *dependency != index);
            for dependency in &mut step.dependencies {
                if *dependency > index {
                    *dependency -= 1;
                }
            }
        }
        true
    }
}

#[derive(Default)]
pub(in crate::conversation_view::thread_view) struct WorkPlanState {
    plan: Option<WorkPlan>,
    unavailable: bool,
}

impl WorkPlanState {
    pub(in crate::conversation_view::thread_view) fn load(
        id: ThreadId,
        agent: &AgentId,
        thread: &AcpThread,
        cx: &App,
    ) -> Self {
        if thread.parent_session_id().is_some() {
            return Self::default();
        }
        let plan = read_plan(id, cx).and_then(|raw| {
            raw.map(|raw| serde_json::from_str::<WorkPlan>(&raw))
                .transpose()
                .map_err(Into::into)
        });
        match plan {
            Ok(None) => Self::default(),
            Ok(Some(plan)) if plan.valid() && Self::matches(&plan, agent, thread, cx) => Self {
                plan: Some(plan),
                unavailable: false,
            },
            _ => Self {
                plan: None,
                unavailable: true,
            },
        }
    }

    fn folders(thread: &AcpThread, cx: &App) -> Vec<PathBuf> {
        thread
            .work_dirs()
            .cloned()
            .unwrap_or_else(|| thread.project().read(cx).default_path_list(cx))
            .paths()
            .to_vec()
    }

    fn matches(plan: &WorkPlan, agent: &AgentId, thread: &AcpThread, cx: &App) -> bool {
        plan.agent == agent.as_ref() && plan.folders == Self::folders(thread, cx)
    }

    pub(super) fn permits(&self, agent: &AgentId, thread: &AcpThread, cx: &App) -> bool {
        !self.unavailable
            && self
                .plan
                .as_ref()
                .is_none_or(|plan| Self::matches(plan, agent, thread, cx))
            && !thread.project().read(cx).is_shared()
            && !project::trusted_worktrees::TrustedWorktrees::has_restricted_worktrees(
                &thread.project().read(cx).worktree_store(),
                cx,
            )
    }
}

#[derive(Clone, Copy, PartialEq)]
enum StepAction {
    Objective,
    Edit,
    Verify,
    Revise,
}

struct StepDialog {
    view: WeakEntity<ThreadView>,
    snapshot: WorkPlan,
    generation: u64,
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
    fn cancel(&mut self, cx: &mut Context<Self>) {
        if self.snapshot.objective.is_empty()
            && self.snapshot.steps.is_empty()
            && let Some(view) = self.view.upgrade()
        {
            view.update(cx, |view, cx| {
                if view.work_plan.plan.as_ref() == Some(&self.snapshot) {
                    view.work_plan.plan = None;
                    view.show_work_steps = false;
                    cx.notify();
                }
            });
        }
        cx.emit(DismissEvent);
    }

    fn confirm(&mut self, cx: &mut Context<Self>) {
        let value = self.editor.read(cx).text(cx);
        let mut text = value.trim().to_owned();
        let title = matches!(self.action, StepAction::Edit | StepAction::Objective);
        if text.is_empty() || text.chars().count() > if title { MAX_TITLE } else { MAX_NOTE } {
            self.error = Some(if title {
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
        let result = view.update(cx, |view, cx| {
            if !view.can_run_work_action(cx)
                || !view.owns_composer(cx)
                || view.thread.read(cx).activity_generation() != self.generation
                || view.work_plan.plan.as_ref() != Some(&self.snapshot)
            {
                return Err(ui::t("Plan changed. Review it again."));
            }
            if let Some(validation) = &self.validation {
                if view.step_evidence(self.index, cx).as_ref() != Some(validation) {
                    return Err(ui::t("Verification expired. Review the latest result."));
                }
                text.push('\n');
                text.push_str(validation);
            }
            let mut plan = self.snapshot.clone();
            if !plan.apply(self.action, self.index, text, self.dependencies.clone()) {
                return Err(if self.action == StepAction::Edit {
                    ui::t("Steps cannot depend on each other in a cycle.")
                } else {
                    ui::t("Check the prerequisites and note length.")
                });
            }
            view.save_work_plan(plan, cx);
            Ok(())
        });
        match result {
            Ok(()) => cx.emit(DismissEvent),
            Err(error) => {
                self.error = Some(error);
                cx.notify();
            }
        }
    }
}

impl Render for StepDialog {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (title, placeholder, submit) = match self.action {
            StepAction::Objective => (ui::t("Edit goal"), ui::t("Goal"), ui::t("Save")),
            StepAction::Edit => (ui::t("Plan step"), ui::t("Task"), ui::t("Save")),
            StepAction::Verify => (
                ui::t("Verify step"),
                ui::t("What did you check?"),
                ui::t("Mark verified"),
            ),
            StepAction::Revise => (
                ui::t("Revise"),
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
            .on_action(cx.listener(|this, _: &menu::Cancel, _, cx| this.cancel(cx)))
            .on_action(cx.listener(|this, _: &menu::Confirm, _, cx| this.confirm(cx)))
            .on_mouse_down_out(cx.listener(|this, _, _, cx| this.cancel(cx)))
            .child(
                Label::new(if self.action == StepAction::Objective {
                    title.to_owned()
                } else {
                    format!("{} · {}", title, self.index + 1)
                })
                .weight(gpui::FontWeight::MEDIUM),
            )
            .when(
                matches!(self.action, StepAction::Verify | StepAction::Revise),
                |dialog| {
                    dialog.when_some(self.snapshot.steps.get(self.index), |dialog, title| {
                        dialog.child(Label::new(title.title.clone()).size(LabelSize::Small))
                    })
                },
            )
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
                                            .label(format!("{}. {}", index + 1, title.title))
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
                            .on_click(cx.listener(|this, _, _, cx| this.cancel(cx))),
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
    pub(in crate::conversation_view) fn has_work_plan(&self) -> bool {
        self.work_plan.plan.is_some() || self.work_plan.unavailable
    }

    pub(in crate::conversation_view::thread_view) fn start_work_plan(
        &mut self,
        goal: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.can_run_work_action(cx) || !self.owns_composer(cx) || self.has_work_plan() {
            return;
        }
        self.details = None;
        self.show_work_steps = true;
        self.work_plan.plan = Some(WorkPlan {
            agent: self.agent_id.to_string(),
            folders: WorkPlanState::folders(self.thread.read(cx), cx),
            goal,
            objective: String::new(),
            steps: Vec::new(),
        });
        self.open_step_dialog(
            0,
            if goal {
                StepAction::Objective
            } else {
                StepAction::Edit
            },
            window,
            cx,
        );
    }

    fn save_work_plan(&mut self, plan: WorkPlan, cx: &mut Context<Self>) {
        let value = match serde_json::to_string(&plan) {
            Ok(value) => value,
            Err(error) => {
                self.handle_thread_error(anyhow!(error), cx);
                return;
            }
        };
        persist_plan(self.root_thread_id, Some(value), Some(cx.weak_entity()), cx);
        self.checks.plan_changed();
        self.work_plan.plan = Some(plan);
        self.show_work_steps = true;
        cx.notify();
    }

    pub(in crate::conversation_view::thread_view) fn review_targets(
        &self,
        cx: &App,
    ) -> Vec<(usize, (String, String))> {
        let Some(plan) = self.work_plan.plan.as_ref() else {
            return Vec::new();
        };
        if !self.can_run_work_action(cx) {
            return Vec::new();
        }
        let generation = self.thread.read(cx).activity_generation();
        plan.steps
            .iter()
            .enumerate()
            .filter(|(_, step)| step.evidence.is_none() && plan.prerequisites_met(step))
            .map(|(index, step)| {
                (
                    index,
                    (
                        step.id.to_string(),
                        format!("{}:{generation}", self.session_id),
                    ),
                )
            })
            .collect()
    }

    fn step_evidence(&self, index: usize, cx: &App) -> Option<String> {
        let (_, (step, turn)) = self
            .review_targets(cx)
            .into_iter()
            .find(|(target, _)| *target == index)?;
        self.verification_evidence(&step, &turn, cx)
    }

    fn open_step_dialog(
        &mut self,
        index: usize,
        action: StepAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.can_run_work_action(cx) || !self.owns_composer(cx) {
            return;
        }
        let Some(snapshot) = self.work_plan.plan.clone() else {
            return;
        };
        let validation = if action == StepAction::Verify {
            self.step_evidence(index, cx)
        } else {
            None
        };
        let generation = self.thread.read(cx).activity_generation();
        let dependencies = if index == snapshot.steps.len() {
            index.checked_sub(1).into_iter().collect()
        } else {
            snapshot
                .steps
                .get(index)
                .map(|step| step.dependencies.clone())
                .unwrap_or_default()
        };
        let view = cx.weak_entity();
        self.show_work_steps = true;
        self.workspace
            .update(cx, |workspace, cx| {
                workspace.toggle_modal(window, cx, |window, cx| {
                    let editor = cx.new(|cx| {
                        let mut editor = Editor::single_line(window, cx);
                        let initial = match action {
                            StepAction::Objective => Some(snapshot.objective.clone()),
                            StepAction::Edit => {
                                snapshot.steps.get(index).map(|step| step.title.clone())
                            }
                            StepAction::Revise => snapshot
                                .steps
                                .get(index)
                                .and_then(|step| step.remaining.clone()),
                            StepAction::Verify => None,
                        };
                        if let Some(text) = initial {
                            editor.set_text(text, window, cx);
                        }
                        editor
                    });
                    StepDialog {
                        view,
                        snapshot,
                        generation,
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

    fn clear_work_plan(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.can_run_work_action(cx) || !self.owns_composer(cx) {
            return;
        }
        let Some(snapshot) = self.work_plan.plan.clone() else {
            return;
        };
        let confirm = (!snapshot.steps.is_empty() || !snapshot.objective.is_empty()).then(|| {
            window.prompt(
                gpui::PromptLevel::Warning,
                ui::t("Clear this plan?"),
                Some(ui::t(
                    "This removes the steps and your verification notes from this conversation.",
                )),
                &[
                    gpui::PromptButton::cancel(ui::t("Cancel")),
                    gpui::PromptButton::new(ui::t("Clear plan")),
                ],
                cx,
            )
        });
        cx.spawn(async move |this, cx| {
            if let Some(confirm) = confirm
                && !matches!(confirm.await, Ok(1))
            {
                return;
            }
            this.update(cx, |this, cx| {
                if this.work_plan.plan.as_ref() == Some(&snapshot)
                    && this.can_run_work_action(cx)
                    && this.owns_composer(cx)
                {
                    this.checks.plan_changed();
                    this.work_plan.plan = None;
                    persist_plan(this.root_thread_id, None, Some(cx.weak_entity()), cx);
                    this.show_work_steps = false;
                    cx.notify();
                }
            })
            .log_err();
        })
        .detach();
    }

    fn draft_step(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        if !self.can_run_work_action(cx)
            || !self.owns_composer(cx)
            || !self.message_editor.read(cx).is_empty(cx)
        {
            return;
        }
        let Some(plan) = self.work_plan.plan.as_ref() else {
            return;
        };
        let Some(step) = plan.steps.get(index) else {
            return;
        };
        if step.evidence.is_some() || !plan.prerequisites_met(step) {
            return;
        }
        let draft = [
            Some(plan.objective.as_str()),
            Some(step.title.as_str()),
            step.remaining.as_deref(),
        ]
        .into_iter()
        .flatten()
        .filter(|value| !value.is_empty())
        .join("\n\n");
        self.message_editor
            .update(cx, |editor, cx| editor.insert_text(&draft, window, cx));
        self.message_editor.focus_handle(cx).focus(window, cx);
    }

    fn render_work_step(
        &self,
        index: usize,
        step: &Step,
        plan: &WorkPlan,
        idle: bool,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let verified = step.evidence.is_some();
        let ready = !verified && plan.prerequisites_met(step);
        let (label, color) = if verified {
            (ui::t("Verified by you"), Color::Success)
        } else if ready {
            (ui::t("Ready"), Color::Accent)
        } else {
            (ui::t("Blocked"), Color::Muted)
        };
        let dependencies = step.dependencies.iter().map(|index| index + 1).join(", ");
        let id = step.id;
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
                        Label::new((index + 1).to_string())
                            .color(color)
                            .size(LabelSize::Small),
                    )
                    .child(
                        div().flex_1().min_w_0().child(
                            Label::new(step.title.clone())
                                .size(LabelSize::Small)
                                .weight(gpui::FontWeight::MEDIUM),
                        ),
                    )
                    .when(idle && !verified, |row| {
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
                                        && this.owns_composer(cx)
                                        && let Some(mut plan) = this.work_plan.plan.clone()
                                        && plan.steps.get(index).is_some_and(|step| step.id == id)
                                        && plan.remove(index)
                                    {
                                        this.save_work_plan(plan, cx)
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
                    .when(idle && ready, |row| {
                        row.child(div().flex_1())
                            .child(
                                Button::new(("draft-step", index), ui::t("Create draft"))
                                    .disabled(!self.message_editor.read(cx).is_empty(cx))
                                    .label_size(LabelSize::Small)
                                    .tooltip(Tooltip::text(ui::t(
                                        "Copy this step into the empty composer for review.",
                                    )))
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.draft_step(index, window, cx)
                                    })),
                            )
                            .child(
                                Button::new(("revise-step", index), ui::t("Revise"))
                                    .label_size(LabelSize::Small)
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
            .when_some(step.remaining.as_deref(), |row, text| {
                row.child(
                    Label::new(format!("{} · {text}", ui::t("Unfinished work only")))
                        .size(LabelSize::Small),
                )
            })
            .when_some(step.evidence.as_deref(), |row, text| {
                row.child(
                    Label::new(format!("{} · {text}", ui::t("User verification")))
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                )
            })
    }

    pub(in crate::conversation_view::thread_view) fn render_work_plan(
        &self,
        cx: &Context<Self>,
    ) -> Option<AnyElement> {
        if self.work_plan.unavailable
            || (self.work_plan.plan.is_some()
                && !self
                    .work_plan
                    .permits(&self.agent_id, self.thread.read(cx), cx))
        {
            return Some(
                div()
                    .px_3()
                    .child(
                        Label::new(ui::t(
                            "This plan is unavailable. Its saved copy has been kept.",
                        ))
                        .color(Color::Warning)
                        .size(LabelSize::Small),
                    )
                    .into_any_element(),
            );
        }
        let plan = self.work_plan.plan.as_ref()?;
        let idle = self.can_run_work_action(cx);
        let title = if plan.goal {
            ui::t("Goal")
        } else {
            ui::t("Plan")
        };
        let count = plan.steps.len();
        let verified = plan.verified_count();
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
                        .child(
                            Button::new("work-steps", format!("{title} · {verified}/{count}"))
                                .start_icon(
                                    Icon::new(if self.show_work_steps {
                                        IconName::ChevronDown
                                    } else {
                                        IconName::ChevronRight
                                    })
                                    .size(IconSize::XSmall),
                                )
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.show_work_steps = !this.show_work_steps;
                                    cx.notify();
                                })),
                        )
                        .child(div().flex_1())
                        .when(idle, |row| {
                            row.child(
                                IconButton::new("edit-goal", IconName::Pencil)
                                    .icon_size(IconSize::Small)
                                    .tooltip(Tooltip::text(ui::t("Edit goal")))
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.open_step_dialog(0, StepAction::Objective, window, cx)
                                    })),
                            )
                            .when(count < MAX_STEPS, |row| {
                                row.child(
                                    IconButton::new("add-step", IconName::Plus)
                                        .tooltip(Tooltip::text(ui::t("Add step")))
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.open_step_dialog(
                                                count,
                                                StepAction::Edit,
                                                window,
                                                cx,
                                            )
                                        })),
                                )
                            })
                            .child(
                                IconButton::new("clear-plan", IconName::Close)
                                    .icon_size(IconSize::Small)
                                    .tooltip(Tooltip::text(ui::t("Clear plan")))
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.clear_work_plan(window, cx)
                                    })),
                            )
                        }),
                )
                .when(!plan.objective.is_empty(), |panel| {
                    panel.child(
                        Label::new(plan.objective.clone())
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                    )
                })
                .when(count > 0, |panel| {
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
                                    .w(relative(verified as f32 / count as f32)),
                            ),
                    )
                })
                .when(self.show_work_steps, |panel| {
                    panel.children(
                        plan.steps.iter().enumerate().map(|(index, step)| {
                            self.render_work_step(index, step, plan, idle, cx)
                        }),
                    )
                })
                .into_any_element(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::conversation_view::tests::{
        StubAgentServer, active_thread, add_to_workspace_with_size, init_test,
        setup_conversation_view_with_initial_content_opt,
    };
    use gpui::TestAppContext;

    fn manual_plan() -> WorkPlan {
        WorkPlan {
            agent: "runtime".into(),
            folders: vec![PathBuf::from("project")],
            goal: true,
            objective: "Verify startup".into(),
            steps: Vec::new(),
        }
    }

    #[test]
    fn work_plan_requires_verified_dependencies_and_rejects_cycles() {
        let mut plan = manual_plan();
        assert!(plan.apply(StepAction::Edit, 0, "inspect file".into(), vec![]));
        assert!(plan.apply(StepAction::Edit, 1, "check".into(), vec![0]));
        for (index, dependencies) in [(0, vec![1]), (1, vec![1]), (1, vec![2])] {
            assert!(
                !plan
                    .clone()
                    .apply(StepAction::Edit, index, "invalid".into(), dependencies)
            );
        }
        assert!(
            !plan
                .clone()
                .apply(StepAction::Verify, 1, "blocked".into(), vec![])
        );
        assert!(
            !plan
                .clone()
                .apply(StepAction::Verify, 0, "  ".into(), vec![])
        );
        assert!(
            !plan
                .clone()
                .apply(StepAction::Verify, 0, "u".repeat(MAX_NOTE + 1), vec![])
        );
        let mut removed = plan.clone();
        assert!(removed.remove(0));
        assert!(
            removed
                .steps
                .first()
                .expect("retained step")
                .dependencies
                .is_empty()
        );
        let previous = plan.steps.first().expect("step").id;
        assert!(plan.apply(StepAction::Revise, 0, "need unit test".into(), vec![]));
        assert_ne!(plan.steps.first().expect("updated step").id, previous);
        assert_eq!(
            plan.steps.first().expect("step").remaining.as_deref(),
            Some("need unit test")
        );
        assert!(plan.apply(StepAction::Verify, 0, "five tests passed".into(), vec![]));
        assert!(!plan.remove(0));
        assert!(plan.apply(StepAction::Verify, 1, "verified startup".into(), vec![]));
        assert_eq!(plan.verified_count(), 2);
        let json = serde_json::to_string(&plan).expect("saved plan");
        assert_eq!(
            serde_json::from_str::<WorkPlan>(&json).expect("restored plan"),
            plan
        );
    }

    #[gpui::test]
    async fn test_work_plan_lifecycle_and_permissions(cx: &mut TestAppContext) {
        init_test(cx);
        let (conversation, cx) = setup_conversation_view_with_initial_content_opt(
            StubAgentServer::default_response(),
            None,
            true,
            cx,
        )
        .await;
        add_to_workspace_with_size(conversation.clone(), true, cx);
        let view = active_thread(&conversation, cx);
        let workspace = view.read_with(cx, |view, _| view.workspace.upgrade().expect("workspace"));
        view.update_in(cx, |view, window, cx| {
            assert!(view.can_run_work_action(cx));
            view.message_editor
                .update(cx, |editor, cx| editor.set_text("/goal", window, cx));
            view.send(window, cx);
            assert!(view.message_editor.read(cx).is_empty(cx));
        });
        cx.run_until_parked();
        let dialog = workspace.read_with(cx, |workspace, cx| {
            workspace
                .active_modal::<StepDialog>(cx)
                .expect("goal dialog")
        });
        dialog.update_in(cx, |dialog, window, cx| {
            dialog
                .editor
                .update(cx, |editor, cx| editor.set_text("Smoke test", window, cx));
            dialog.confirm(cx);
        });
        cx.run_until_parked();
        let id = view.update_in(cx, |view, window, cx| {
            let mut plan = view.work_plan.plan.clone().expect("saved plan");
            assert_eq!(plan.objective, "Smoke test");
            assert!(plan.goal);
            assert!(plan.apply(StepAction::Edit, 0, "Inspect the status".into(), vec![]));
            assert!(plan.apply(StepAction::Edit, 1, "Verify".into(), vec![0]));
            view.save_work_plan(plan.clone(), cx);
            view.draft_step(1, window, cx);
            assert!(view.message_editor.read(cx).is_empty(cx));
            view.draft_step(0, window, cx);
            assert_eq!(
                view.message_editor.read(cx).text(cx),
                "Smoke test\n\nInspect the status"
            );
            assert_eq!(
                view.review_targets(cx)
                    .into_iter()
                    .map(|(index, _)| index)
                    .collect::<Vec<_>>(),
                vec![0]
            );
            assert!(plan.apply(StepAction::Verify, 0, "confirmed in IDE".into(), vec![]));
            view.save_work_plan(plan.clone(), cx);
            let thread = view.thread.read(cx);
            assert!(thread.entries().is_empty() && thread.latest_submission_id().is_none());
            assert!(thread.subagents().next().is_none());
            let immediate = WorkPlanState::load(view.root_thread_id, &view.agent_id, thread, cx);
            assert_eq!(immediate.plan, Some(plan));
            view.root_thread_id
        });
        cx.run_until_parked();
        view.update_in(cx, |view, window, cx| {
            let thread = view.thread.read(cx);
            assert!(has_work_plan(id, cx));
            let restored = WorkPlanState::load(id, &view.agent_id, thread, cx);
            let plan = restored.plan.expect("restore by owner");
            assert_eq!(plan.verified_count(), 1);
            assert_eq!(
                plan.steps.first().expect("first").evidence.as_deref(),
                Some("confirmed in IDE")
            );
            assert_eq!(plan.steps.last().expect("next").dependencies, vec![0]);
            assert!(WorkPlanState::load(id, &"other".into(), thread, cx).unavailable);
            assert!(!has_work_plan(ThreadId::new(), cx));
            assert!(thread.entries().is_empty());
            view.open_step_dialog(1, StepAction::Verify, window, cx);
        });
        cx.run_until_parked();
        let dialog = workspace.read_with(cx, |workspace, cx| {
            workspace
                .active_modal::<StepDialog>(cx)
                .expect("verification dialog")
        });
        view.update(cx, |view, cx| {
            view.message_editor
                .update(cx, |editor, cx| editor.set_read_only(true, cx));
            assert!(!view.can_run_work_action(cx));
        });
        dialog.update_in(cx, |dialog, window, cx| {
            dialog
                .editor
                .update(cx, |editor, cx| editor.set_text("expired", window, cx));
            dialog.confirm(cx);
            assert_eq!(dialog.error, Some(ui::t("Plan changed. Review it again.")));
        });
        view.read_with(cx, |view, cx| {
            assert_eq!(
                view.work_plan
                    .plan
                    .as_ref()
                    .expect("original")
                    .verified_count(),
                1
            );
            assert!(view.thread.read(cx).entries().is_empty());
        });
        cx.update(|_, cx| forget_work_plan(id, cx));
        cx.run_until_parked();
        cx.read(|cx| assert!(!has_work_plan(id, cx)));
    }

    #[gpui::test]
    async fn corrupt_work_plan_cannot_be_overwritten_by_a_new_plan(cx: &mut TestAppContext) {
        init_test(cx);
        let (conversation, cx) = setup_conversation_view_with_initial_content_opt(
            StubAgentServer::default_response(),
            None,
            true,
            cx,
        )
        .await;
        let view = active_thread(&conversation, cx);
        view.update(cx, |view, cx| {
            let id = view.root_thread_id;
            persist_plan(id, Some("{broken".into()), None, cx);
            let state = WorkPlanState::load(id, &view.agent_id, view.thread.read(cx), cx);
            assert!(state.unavailable && state.plan.is_none());
            assert!(!state.permits(&view.agent_id, view.thread.read(cx), cx));
            assert!(has_work_plan(id, cx));
        });
        cx.run_until_parked();
        view.read_with(cx, |view, cx| {
            assert_eq!(
                read_plan(view.root_thread_id, cx)
                    .expect("raw plan")
                    .as_deref(),
                Some("{broken")
            )
        });
    }
}
