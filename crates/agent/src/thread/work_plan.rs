use super::*;

mod execution;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum WorkPhase {
    Planning,
    Running,
    Paused,
    Review,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum WorkStepState {
    Blocked,
    Ready,
    Running,
    Review,
    Failed,
    Unknown,
    Verified,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Attempt {
    batch: String,
    session: String,
    state: WorkStepState,
    evidence: Option<String>,
}

impl Attempt {
    fn state(&self) -> WorkStepState {
        if self.state == WorkStepState::Verified
            && self
                .evidence
                .as_deref()
                .is_none_or(|note| note.trim().is_empty())
        {
            return WorkStepState::Unknown;
        }
        self.state
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Step {
    dependencies: Vec<usize>,
    attempts: Vec<Attempt>,
    remaining: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Worker {
    parent: WeakEntity<Thread>,
    batch: String,
    index: usize,
    prompt: Option<String>,
    charged_tokens: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkPlan {
    pub objective: String,
    pub steps: Vec<String>,
    pub phase: WorkPhase,
    pub requests: u16,
    pub token_base: u64,
    pub started_at: DateTime<Utc>,
    pub persistent: bool,
    #[serde(default)]
    progress: Vec<Step>,
    #[serde(default)]
    worker_tokens: u64,
    #[serde(skip)]
    worker: Option<Worker>,
}

impl WorkPlan {
    pub const REQUEST_LIMIT: u16 = 32;
    pub const TOKEN_LIMIT: u64 = 250_000;
    pub const MINUTES: i64 = 30;
    pub const MAX_STEPS: usize = 32;
    const MAX_PARALLEL: usize = 4;

    fn new(persistent: bool) -> Self {
        Self {
            objective: String::new(),
            steps: Vec::new(),
            phase: WorkPhase::Planning,
            requests: 0,
            token_base: 0,
            started_at: Utc::now(),
            persistent,
            progress: Vec::new(),
            worker_tokens: 0,
            worker: None,
        }
    }

    pub fn exhausted(&self, tokens: u64) -> bool {
        self.requests >= Self::REQUEST_LIMIT
            || tokens
                .saturating_sub(self.token_base)
                .saturating_add(self.worker_tokens)
                >= Self::TOKEN_LIMIT
            || Utc::now() - self.started_at >= chrono::Duration::minutes(Self::MINUTES)
    }

    pub(super) fn restored(mut self) -> Self {
        self.worker = None;
        if self.progress.len() != self.steps.len() {
            // Older records tracked one turn for the whole plan, without individual outcomes.
            let legacy = self.phase != WorkPhase::Planning;
            let steps = std::mem::take(&mut self.steps);
            self.replace_steps(steps);
            if legacy {
                let batch = Uuid::new_v4().to_string();
                for step in &mut self.progress {
                    step.attempts.push(Attempt {
                        batch: batch.clone(),
                        session: String::new(),
                        state: WorkStepState::Unknown,
                        evidence: None,
                    });
                }
                self.phase = WorkPhase::Paused;
            }
        }
        if self.phase == WorkPhase::Running {
            self.interrupt();
        }
        self
    }

    fn replace_steps(&mut self, steps: Vec<String>) {
        self.progress = (0..steps.len())
            .map(|index| Step {
                dependencies: index.checked_sub(1).into_iter().collect(),
                attempts: Vec::new(),
                remaining: None,
            })
            .collect();
        self.steps = steps;
    }

    fn collect_steps(text: &str) -> Vec<String> {
        let mut in_code = false;
        text.lines()
            .filter_map(|line| {
                let line = line.trim();
                if line.starts_with("```") || line.starts_with("~~~") {
                    in_code = !in_code;
                    return None;
                }
                if in_code {
                    return None;
                }
                let item = line
                    .strip_prefix("- [ ] ")
                    .or_else(|| line.strip_prefix("* [ ] "))
                    .or_else(|| line.strip_prefix("- "))
                    .or_else(|| {
                        line.split_once(". ")
                            .filter(|(number, _)| number.parse::<u16>().is_ok())
                            .map(|(_, body)| body)
                    })?;
                (!item.trim().is_empty()).then(|| item.trim().chars().take(300).collect())
            })
            .take(Self::MAX_STEPS)
            .collect()
    }

    pub fn dependencies(&self, index: usize) -> &[usize] {
        self.progress
            .get(index)
            .map_or(&[], |step| &step.dependencies)
    }

    pub fn step_execution(&self, index: usize) -> Option<(&str, &str)> {
        let attempt = self.progress.get(index)?.attempts.last()?;
        Some((&attempt.batch, &attempt.session))
    }

    pub fn step_history(&self, index: usize) -> impl Iterator<Item = (&str, &str, WorkStepState)> {
        self.progress
            .get(index)
            .into_iter()
            .flat_map(|step| &step.attempts)
            .map(|attempt| {
                (
                    attempt.batch.as_str(),
                    attempt.session.as_str(),
                    attempt.state(),
                )
            })
    }

    pub fn evidence(&self, index: usize) -> Option<&str> {
        self.progress
            .get(index)?
            .attempts
            .last()?
            .evidence
            .as_deref()
    }

    pub fn remaining(&self, index: usize) -> Option<&str> {
        self.progress.get(index)?.remaining.as_deref()
    }

    fn dependencies_verified(&self, index: usize) -> bool {
        self.dependencies(index).iter().all(|required| {
            self.progress
                .get(*required)
                .and_then(|step| step.attempts.last())
                .is_some_and(|attempt| attempt.state() == WorkStepState::Verified)
        })
    }

    pub fn step_state(&self, index: usize) -> WorkStepState {
        let Some(step) = self.progress.get(index) else {
            return WorkStepState::Blocked;
        };
        if step.remaining.is_none()
            && let Some(attempt) = step.attempts.last()
        {
            return attempt.state();
        }
        if self.dependencies_verified(index) {
            WorkStepState::Ready
        } else {
            WorkStepState::Blocked
        }
    }

    pub fn verified_count(&self) -> usize {
        (0..self.steps.len())
            .filter(|index| self.step_state(*index) == WorkStepState::Verified)
            .count()
    }

    pub fn completed(&self) -> bool {
        !self.steps.is_empty() && self.verified_count() == self.steps.len()
    }

    // A topological pass also rejects invalid indices from stale or damaged records.
    fn valid_graph(&self) -> bool {
        if self.progress.len() != self.steps.len() || self.steps.len() > Self::MAX_STEPS {
            return false;
        }
        let mut resolved = HashSet::default();
        loop {
            let before = resolved.len();
            for (index, step) in self.progress.iter().enumerate() {
                if step
                    .dependencies
                    .iter()
                    .all(|required| resolved.contains(required))
                {
                    resolved.insert(index);
                }
            }
            if resolved.len() == before {
                return resolved.len() == self.steps.len();
            }
        }
    }

    pub fn ready_steps(&self) -> Vec<usize> {
        if self.phase == WorkPhase::Running
            || self.objective.trim().is_empty()
            || !self.valid_graph()
        {
            return Vec::new();
        }
        (0..self.steps.len())
            .filter(|index| self.step_state(*index) == WorkStepState::Ready)
            .take(Self::MAX_PARALLEL)
            .collect()
    }

    fn begin_batch(
        &mut self,
        workers: &[(usize, String)],
        tokens: u64,
        renew: bool,
    ) -> Option<String> {
        let ready = self.ready_steps();
        if ready.is_empty()
            || workers.iter().map(|(index, _)| *index).ne(ready)
            || workers.iter().any(|(_, session)| session.is_empty())
        {
            return None;
        }
        if self.phase == WorkPhase::Planning || (renew && self.exhausted(tokens)) {
            self.requests = 0;
            self.token_base = tokens;
            self.worker_tokens = 0;
            self.started_at = Utc::now();
        } else if self.exhausted(tokens) {
            return None;
        }
        let batch = Uuid::new_v4().to_string();
        for (index, session) in workers {
            let step = self.progress.get_mut(*index)?;
            step.remaining = None;
            step.attempts.push(Attempt {
                batch: batch.clone(),
                session: session.clone(),
                state: WorkStepState::Running,
                evidence: None,
            });
        }
        self.phase = WorkPhase::Running;
        Some(batch)
    }

    fn active(&self, index: usize, batch: &str, session: &str) -> bool {
        self.phase == WorkPhase::Running
            && self.step_state(index) == WorkStepState::Running
            && self.step_execution(index) == Some((batch, session))
    }

    fn finish_step(&mut self, index: usize, batch: &str, session: &str, state: WorkStepState) {
        if !self.active(index, batch, session) {
            return;
        }
        if let Some(attempt) = self
            .progress
            .get_mut(index)
            .and_then(|step| step.attempts.last_mut())
        {
            attempt.state = state;
        }
        if !(0..self.steps.len()).any(|index| self.step_state(index) == WorkStepState::Running) {
            self.phase = if (0..self.steps.len()).any(|index| {
                matches!(
                    self.step_state(index),
                    WorkStepState::Failed | WorkStepState::Unknown
                )
            }) {
                WorkPhase::Paused
            } else {
                WorkPhase::Review
            };
        }
    }

    fn interrupt(&mut self) {
        for step in &mut self.progress {
            if let Some(attempt) = step.attempts.last_mut()
                && attempt.state == WorkStepState::Running
            {
                attempt.state = WorkStepState::Unknown;
            }
        }
        self.phase = WorkPhase::Paused;
    }
}

impl Thread {
    pub fn work_plan(&self) -> Option<&WorkPlan> {
        self.work_plan.as_ref().filter(|_| !self.is_subagent())
    }

    pub fn can_change_plan(&self) -> bool {
        self.running_turn.is_none()
            && self.running_subagents.is_empty()
            && !self.has_running_terminals()
            && !self.is_subagent()
            && !self
                .work_plan
                .as_ref()
                .is_some_and(|plan| plan.phase == WorkPhase::Running)
    }

    pub fn start_plan(&mut self, persistent: bool, cx: &mut Context<Self>) -> bool {
        if self.work_plan.is_some() || !self.can_change_plan() {
            return false;
        }
        self.work_plan = Some(WorkPlan::new(persistent));
        cx.notify();
        true
    }

    pub fn edit_work_step(
        &mut self,
        index: usize,
        title: String,
        mut dependencies: Vec<usize>,
        cx: &mut Context<Self>,
    ) -> bool {
        let title = title.trim();
        if !self.can_change_plan() || title.is_empty() || title.chars().count() > 300 {
            return false;
        }
        let Some(plan) = self
            .work_plan
            .as_mut()
            .filter(|plan| plan.phase == WorkPhase::Planning)
        else {
            return false;
        };
        let mut edited = plan.clone();
        dependencies.sort_unstable();
        dependencies.dedup();
        let step = Step {
            dependencies,
            attempts: Vec::new(),
            remaining: None,
        };
        if index == edited.steps.len() {
            edited.steps.push(title.to_owned());
            edited.progress.push(step);
        } else if let Some(name) = edited.steps.get_mut(index)
            && let Some(record) = edited.progress.get_mut(index)
        {
            *name = title.to_owned();
            *record = step;
        } else {
            return false;
        }
        if !edited.valid_graph() {
            return false;
        }
        *plan = edited;
        cx.notify();
        true
    }

    pub fn remove_work_step(&mut self, index: usize, cx: &mut Context<Self>) -> bool {
        if !self.can_change_plan() {
            return false;
        }
        let Some(plan) = self
            .work_plan
            .as_mut()
            .filter(|plan| plan.phase == WorkPhase::Planning)
        else {
            return false;
        };
        if index >= plan.steps.len() || index >= plan.progress.len() {
            return false;
        }
        let removed = plan.progress.remove(index);
        plan.steps.remove(index);
        for step in &mut plan.progress {
            if step.dependencies.contains(&index) {
                step.dependencies.retain(|required| *required != index);
                step.dependencies.extend(&removed.dependencies);
                step.dependencies.sort_unstable();
                step.dependencies.dedup();
            }
            for required in &mut step.dependencies {
                if *required > index {
                    *required -= 1;
                }
            }
        }
        cx.notify();
        true
    }

    pub fn verify_work_step(
        &mut self,
        index: usize,
        batch: &str,
        evidence: String,
        cx: &mut Context<Self>,
    ) -> bool {
        self.resolve_work_step(index, batch, evidence, true, cx)
    }

    pub fn revise_unfinished_step(
        &mut self,
        index: usize,
        batch: &str,
        remaining: String,
        cx: &mut Context<Self>,
    ) -> bool {
        self.resolve_work_step(index, batch, remaining, false, cx)
    }

    fn resolve_work_step(
        &mut self,
        index: usize,
        batch: &str,
        text: String,
        verified: bool,
        cx: &mut Context<Self>,
    ) -> bool {
        let text = text.trim();
        if !self.can_change_plan() || text.is_empty() || text.chars().count() > 2048 {
            return false;
        }
        let Some(plan) = self.work_plan.as_mut() else {
            return false;
        };
        if !plan.dependencies_verified(index)
            || !matches!(
                plan.step_state(index),
                WorkStepState::Review | WorkStepState::Unknown | WorkStepState::Failed
            )
        {
            return false;
        }
        let Some(step) = plan.progress.get_mut(index) else {
            return false;
        };
        let Some(attempt) = step
            .attempts
            .last_mut()
            .filter(|attempt| attempt.batch == batch)
        else {
            return false;
        };
        if verified {
            attempt.state = WorkStepState::Verified;
            attempt.evidence = Some(text.to_owned());
            if plan.completed() {
                plan.phase = WorkPhase::Review;
            }
        } else {
            step.remaining = Some(text.to_owned());
        }
        cx.notify();
        true
    }

    pub fn clear_plan(&mut self, cx: &mut Context<Self>) {
        if self.can_change_plan() {
            self.work_plan.take();
            cx.notify();
        }
    }

    pub fn pause_plan(&mut self, cx: &mut Context<Self>) {
        if let Some(plan) = self.work_plan.as_mut() {
            if plan.phase != WorkPhase::Planning {
                plan.interrupt();
            }
            for child in self
                .running_subagents
                .iter()
                .filter_map(WeakEntity::upgrade)
            {
                child
                    .update(cx, |child, cx| child.request_cancel(cx))
                    .detach();
            }
            self.stop_running_terminals(cx);
            cx.notify();
        }
    }

    pub(crate) fn plan_read_only(&self) -> bool {
        // Only a freshly bound worker may act. The coordinator stays read-only even
        // when its children are running and database restoration drops the binding.
        self.work_plan.as_ref().is_some_and(|plan| {
            plan.phase != WorkPhase::Running
                || plan
                    .worker
                    .as_ref()
                    .is_none_or(|worker| worker.prompt.is_some())
        })
    }

    pub(super) fn prepare_plan(&mut self) {
        let Some(plan) = self.work_plan.as_ref() else {
            return;
        };
        if plan.phase != WorkPhase::Planning && plan.worker.is_none() {
            return;
        }
        let text = self
            .last_user_message()
            .map(|message| {
                message
                    .content
                    .iter()
                    .filter_map(|block| match block {
                        UserMessageContent::Text(text) => Some(text.as_str()),
                        _ => None,
                    })
                    .collect::<String>()
            })
            .unwrap_or_default();
        if let Some(plan) = &mut self.work_plan {
            if let Some(worker) = &mut plan.worker {
                if worker.prompt.take().as_deref() != Some(text.as_str()) {
                    plan.phase = WorkPhase::Paused;
                }
            } else {
                if plan.objective.is_empty() {
                    plan.objective = text.trim().chars().take(4096).collect();
                }
                plan.replace_steps(Vec::new());
            }
        }
    }

    pub(super) fn finish_plan_turn(&mut self, success: bool, cx: &mut Context<Self>) {
        let Some(plan) = &mut self.work_plan else {
            return;
        };
        if plan.worker.is_some() {
            plan.phase = if success {
                WorkPhase::Review
            } else {
                WorkPhase::Paused
            };
        } else if plan.phase == WorkPhase::Planning && success {
            if let Some(message) = self
                .messages
                .last()
                .and_then(|message| message.as_agent_message())
            {
                let text = message
                    .content
                    .iter()
                    .filter_map(|part| match part {
                        AgentMessageContent::Text(text) => Some(text.as_str()),
                        _ => None,
                    })
                    .collect::<String>();
                plan.replace_steps(WorkPlan::collect_steps(&text));
            }
        }
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn work_plan_never_resumes_on_restore() {
        let mut plan = WorkPlan::new(true);
        plan.objective = "goal".into();
        plan.replace_steps(vec!["step".into()]);
        let batch = plan
            .begin_batch(&[(0, "worker".to_string())], 500, false)
            .expect("start");
        assert!(!plan.exhausted(500));
        assert!(plan.exhausted(500 + WorkPlan::TOKEN_LIMIT));
        plan.requests = WorkPlan::REQUEST_LIMIT;
        assert!(plan.exhausted(500));
        let encoded = serde_json::to_string(&plan).expect("serialize");
        let restored: WorkPlan = serde_json::from_str(&encoded).expect("deserialize");
        let mut restored = restored.restored();
        assert_eq!(restored.phase, WorkPhase::Paused);
        assert_eq!(restored.step_state(0), WorkStepState::Unknown);
        assert!(restored.ready_steps().is_empty());
        restored.finish_step(0, &batch, "worker", WorkStepState::Review);
        assert_eq!(restored.step_state(0), WorkStepState::Unknown);
    }

    #[test]
    fn work_plan_extracts_bounded_checklist() {
        assert_eq!(
            WorkPlan::collect_steps("1. A\n- [ ] B\n~~~\n- ignore\n~~~"),
            ["A", "B"]
        );
        assert_eq!(WorkPlan::collect_steps(&"- test\n".repeat(100)).len(), 32);
    }

    #[test]
    fn work_plan_missing_confirmation_cannot_complete_or_release_dependencies() {
        let mut plan = WorkPlan::new(true);
        plan.objective = "goal".into();
        plan.replace_steps(vec!["step".into()]);
        let batch = plan
            .begin_batch(&[(0, "worker".into())], 0, false)
            .expect("started");
        plan.finish_step(0, &batch, "worker", WorkStepState::Verified);
        let restored = plan.restored();
        assert!(!restored.completed());
        assert_eq!(restored.step_state(0), WorkStepState::Unknown);
    }

    #[test]
    fn work_plan_legacy_results_are_unknown_and_budgets_require_explicit_renewal() {
        let legacy: WorkPlan = serde_json::from_value(serde_json::json!({
            "phase": "Review", "objective": "goal", "steps": ["first", "last"],
            "started_at": Utc::now(), "token_base": 0, "requests": 32, "persistent": true
        }))
        .expect("legacy record");
        let mut restored = legacy.restored();
        assert_eq!(restored.phase, WorkPhase::Paused);
        assert_eq!(restored.step_state(0), WorkStepState::Unknown);
        assert_eq!(restored.dependencies(1), [0]);
        assert!(restored.ready_steps().is_empty());
        restored.progress.first_mut().expect("step").remaining = Some("check local changes".into());
        let workers = [(0, "worker".into())];
        assert!(restored.begin_batch(&workers, 10, false).is_none());
        let batch = restored.begin_batch(&workers, 10, true).expect("renewed");
        assert_eq!(restored.requests, 0);
        assert_eq!(restored.token_base, 10);
        restored.finish_step(0, &batch, "worker", WorkStepState::Review);
        assert_eq!(restored.step_history(0).count(), 2);
        assert_eq!(restored.step_state(1), WorkStepState::Unknown);
        assert!(restored.ready_steps().is_empty());
    }

    #[test]
    fn work_plan_does_not_replay_unverified_or_interrupted_steps() {
        let mut plan = WorkPlan::new(true);
        plan.objective = "goal".into();
        plan.replace_steps(vec!["a".into(), "b".into(), "verify".into()]);
        plan.progress.get_mut(1).expect("b").dependencies.clear();
        plan.progress.get_mut(2).expect("verify").dependencies = vec![0, 1];
        assert_eq!(plan.ready_steps(), [0, 1]);
        let workers = [(0, "a".to_owned()), (1, "b".to_owned())];
        let batch = plan.begin_batch(&workers, 0, false).expect("start batch");
        plan.finish_step(0, &batch, "a", WorkStepState::Review);
        assert_eq!(plan.phase, WorkPhase::Running);
        plan.finish_step(1, &batch, "b", WorkStepState::Review);
        assert_eq!(plan.phase, WorkPhase::Review);
        assert!(
            plan.begin_batch(&workers, 0, false).is_none(),
            "unverified work must not be replayed"
        );
        plan.interrupt();
        assert!(
            plan.begin_batch(&workers, 0, false).is_none(),
            "pause must not discard a review"
        );
        assert_eq!(plan.step_state(2), WorkStepState::Blocked);
        assert!(!plan.completed());
    }
}
