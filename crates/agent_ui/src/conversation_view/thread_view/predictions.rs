use super::*;
use acp_thread::{PredictionMode, PromptSample, PromptSuggestionUpdate};
use futures::StreamExt as _;
use gpui::FutureExt as _;
use ide_ai::prompt_prediction::{Evidence, INSTRUCTION};
use language_model::{LanguageModelCompletionEvent as Event, StopReason};
use project::trusted_worktrees::TrustedWorktrees;
use settings::PromptPredictionSettings;
use workspace::MultiWorkspaceEvent;

const SAMPLE_TIMEOUT: Duration = Duration::from_secs(12);
const OFFER_LIFETIME: Duration = Duration::from_secs(120);

#[derive(Default)]
pub(super) struct Predictions {
    turn: Option<Turn>,
    previous: Option<(Target, usize, Rc<Evidence>)>,
    account_watch: Option<Subscription>,
    frequency: Frequency,
    pub(super) reported_tokens: u64,
}

#[derive(Default)]
struct Frequency {
    ignored: u8,
    skip: u8,
}

impl Frequency {
    fn ignore(&mut self) {
        self.ignored = self.ignored.saturating_add(1);
        self.skip = match self.ignored {
            0..=2 => 0,
            3..=5 => 1,
            _ => 3,
        };
    }

    fn allow(&mut self, enabled: bool) -> bool {
        if !enabled {
            *self = Self::default();
        }
        let allow = self.skip == 0;
        self.skip = self.skip.saturating_sub(1);
        allow
    }
}

#[derive(PartialEq, Clone)]
pub(super) struct Target {
    thread: gpui::EntityId,
    session: acp_v2::SessionId,
    agent: AgentId,
    external_model: Option<String>,
    mode: Option<String>,
    route: PredictionMode,
    policy: PromptPredictionSettings,
}

struct Turn {
    target: Target,
    submission: SubmissionId,
    first_entry: usize,
    generation: Option<u64>,
    evidence: Option<Rc<Evidence>>,
    previous: Option<Rc<Evidence>>,
    // An ACP update can arrive just before the response task confirms completion.
    candidate: Option<String>,
    offer: Option<SharedString>,
    task: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

impl ThreadView {
    fn prediction_target(&self, cx: &App) -> Target {
        let thread = self.thread.read(cx);
        let selected = |category| {
            self.config_options_view
                .as_ref()
                .and_then(|view| view.read(cx).selected_label(category))
        };
        Target {
            thread: self.thread.entity_id(),
            session: thread.session_id().clone(),
            agent: self.agent_id.clone(),
            external_model: selected(acp_v2::SessionConfigOptionCategory::Model)
                .or_else(|| self.current_model_id(cx)),
            mode: selected(acp_v2::SessionConfigOptionCategory::Mode)
                .or_else(|| self.current_mode_id(cx).map(|mode| mode.to_string())),
            route: match thread.connection().prediction_mode(thread.session_id()) {
                PredictionMode::AcpUnnegotiated
                    if !acp_thread::acp_prompt_suggestions_enabled(self.agent_id.as_ref(), cx) =>
                {
                    PredictionMode::Unsupported
                }
                mode => mode,
            },
            policy: AgentSettings::get_global(cx).prompt_predictions.clone(),
        }
    }

    fn prediction_eligible(&self, cx: &Context<Self>) -> bool {
        if self.is_subagent()
            || self.has_pending_request_elicitation(cx)
            || self.show_external_source_prompt_warning
            || self.editing_message.is_some()
            || self.has_queued_messages()
            || self.thread_error.is_some()
            || !acp_thread::prompt_suggestions_enabled(self.agent_id.as_ref(), cx)
            || !self.message_editor.read(cx).accepts_prediction(cx)
            || !self.owns_composer(cx)
            || !self
                .workspace
                .upgrade()
                .is_some_and(|workspace| AgentPanel::is_visible(&workspace, cx))
        {
            return false;
        }
        let thread = self.thread.read(cx);
        let project = thread.project().read(cx);
        !project.is_shared()
            && !crate::agent_panel::ai_disabled(project, cx)
            && !TrustedWorktrees::has_restricted_worktrees(&project.worktree_store(), cx)
            && !thread.reported_quota().is_some_and(|quota| quota.exhausted)
            && !self
                .details
                .as_ref()
                .and_then(|details| details.account.as_ref())
                .is_some_and(|quota| quota.exhausted)
    }

    fn prediction_current(&self, cx: &Context<Self>) -> bool {
        let Some(turn) = &self.predictions.turn else {
            return false;
        };
        let thread = self.thread.read(cx);
        thread.latest_submission_id() == Some(turn.submission)
            && turn.generation == Some(thread.activity_generation())
            && thread.status() == ThreadStatus::Idle
            && !thread.had_error()
            && !thread.is_waiting_for_confirmation()
            && !thread
                .background_work()
                .is_some_and(|work| !work.is_empty())
            && self.prediction_eligible(cx)
            && turn.target == self.prediction_target(cx)
    }

    pub(super) fn prepare_prediction(
        &mut self,
        from_composer: bool,
        contents: &[acp_v2::ContentBlock],
        cx: &mut Context<Self>,
    ) -> Option<Target> {
        if !from_composer
            || !self.prediction_eligible(cx)
            || !Evidence::eligible_user_message(contents)
        {
            self.predictions.previous = None;
            return None;
        }
        let target = self.prediction_target(cx);
        let policy = &target.policy;
        if target
            .mode
            .as_ref()
            .is_some_and(|mode| mode.eq_ignore_ascii_case("plan") || mode.contains("计划"))
            || target.route == PredictionMode::AcpUnnegotiated
            || (target.route == PredictionMode::Acp
                && !acp_thread::acp_prompt_suggestions_enabled(self.agent_id.as_ref(), cx))
            || (target.route == PredictionMode::Unsupported
                && (policy.fallback != Some(true) || policy.model.is_none()))
            || !self
                .predictions
                .frequency
                .allow(policy.reduce_on_ignore != Some(false))
        {
            self.predictions.previous = None;
            return None;
        }
        Some(target)
    }

    pub(super) fn begin_prediction(
        &mut self,
        submission: SubmissionId,
        target: Target,
        cx: &mut Context<Self>,
    ) {
        let policy = &target.policy;
        let first_entry = self.thread.read(cx).entries().len();
        let previous = self
            .predictions
            .previous
            .take()
            .and_then(|(old, end, evidence)| {
                (old == target && first_entry == end).then_some(evidence)
            });
        let mut subscriptions = Vec::new();
        subscriptions.push(cx.observe_global::<SettingsStore>(|this, cx| {
            if this.predictions.turn.as_ref().is_some_and(|turn| {
                !acp_thread::prompt_suggestions_enabled(this.agent_id.as_ref(), cx)
                    || crate::agent_panel::ai_disabled(this.thread.read(cx).project().read(cx), cx)
                    || turn.target.policy != AgentSettings::get_global(cx).prompt_predictions
            }) {
                this.dismiss_prediction(false, cx);
            }
        }));
        if let Some(workspace) = self.workspace.upgrade() {
            if let Some(panel) = workspace.read(cx).panel::<AgentPanel>(cx) {
                subscriptions.push(
                    cx.subscribe(&panel, |this, _, event: &AgentPanelEvent, cx| {
                        if matches!(event, AgentPanelEvent::ActiveViewChanged)
                            && !this.owns_composer(cx)
                        {
                            this.dismiss_prediction(false, cx);
                        }
                    }),
                );
            }
            if let Some(multi) = workspace
                .read(cx)
                .multi_workspace()
                .and_then(|multi| multi.upgrade())
            {
                subscriptions.push(cx.subscribe(
                    &multi,
                    |this, _, event: &MultiWorkspaceEvent, cx| {
                        if matches!(event, MultiWorkspaceEvent::ActiveWorkspaceChanged { .. }) {
                            this.dismiss_prediction(false, cx);
                        }
                    },
                ));
            }
        }
        if target.route == PredictionMode::Unsupported {
            let destination = policy
                .model
                .as_ref()
                .map(|model| LanguageModelProviderId(model.provider.0.clone().into()));
            self.predictions.account_watch = Some(cx.subscribe(&LanguageModelRegistry::global(cx), move |this, _, event, cx| {
                if matches!(event, language_model::Event::AddedProvider(id) | language_model::Event::RemovedProvider(id) | language_model::Event::ProviderStateChanged(id)
                    if Some(id) == destination.as_ref()) {
                    this.predictions.previous = None;
                    this.dismiss_prediction(false, cx);
                }
            }));
        }
        self.predictions.turn = Some(Turn {
            target,
            submission,
            first_entry,
            generation: None,
            evidence: None,
            candidate: None,
            offer: None,
            task: None,
            previous,
            _subscriptions: subscriptions,
        });
    }

    pub(super) fn on_prediction_activity(
        &mut self,
        event: &AcpThreadEvent,
        cx: &mut Context<Self>,
    ) {
        // An accepted or dismissed offer no longer owns a task, but an edit
        // or rewind must still invalidate the evidence for the next request.
        if matches!(
            event,
            AcpThreadEvent::EntriesRemoved(_)
                | AcpThreadEvent::ConnectionLost
                | AcpThreadEvent::LoadError(_)
                | AcpThreadEvent::ModeUpdated(_)
        ) {
            self.predictions.previous = None;
        }
        if let AcpThreadEvent::EntryUpdated(index) = event {
            if self
                .predictions
                .previous
                .as_ref()
                .is_some_and(|(_, end, _)| index < end)
            {
                self.predictions.previous = None;
            }
            if let Some(turn) = &mut self.predictions.turn
                && *index < turn.first_entry
            {
                turn.previous = None;
            }
        }
        let Some(turn) = &mut self.predictions.turn else {
            return;
        };
        let thread = self.thread.read(cx);
        if thread.latest_submission_id() != Some(turn.submission) {
            self.dismiss_prediction(false, cx);
            return;
        }
        match event {
            AcpThreadEvent::Stopped {
                activity_generation,
                stop_reason,
                ..
            } if thread.activity_generation() == *activity_generation
                && turn.generation.is_none() =>
            {
                if !matches!(stop_reason, Some(acp_v2::StopReason::EndTurn))
                    && !(thread.uses_reported_activity()
                        && stop_reason.is_none()
                        && !thread.had_error())
                {
                    self.dismiss_prediction(false, cx);
                    return;
                }
                turn.generation = Some(*activity_generation);
            }
            AcpThreadEvent::SubmissionUpdated(id)
                if *id == turn.submission && turn.generation.is_some() => {}
            AcpThreadEvent::Error
            | AcpThreadEvent::Refusal
            | AcpThreadEvent::ConnectionLost
            | AcpThreadEvent::LoadError(_)
            | AcpThreadEvent::EntriesRemoved(_)
            | AcpThreadEvent::ModeUpdated(_) => {
                self.dismiss_prediction(false, cx);
                return;
            }
            AcpThreadEvent::StatusChanged | AcpThreadEvent::NewEntry
                if turn.generation.is_some()
                    && (thread.status() != ThreadStatus::Idle
                        || thread.activity_generation() != turn.generation.unwrap_or_default()
                        || matches!(event, AcpThreadEvent::NewEntry)) =>
            {
                self.dismiss_prediction(false, cx);
                return;
            }
            _ => return,
        }
        // Legacy Stopped precedes settlement. Receipt transports may deliver
        // the echo and the idle state in the opposite order.
        let submission = turn.submission;
        cx.spawn(async move |this, cx| {
            this.update(cx, |this, cx| this.start_prediction(submission, cx))
                .ok();
        })
        .detach();
    }

    fn start_prediction(&mut self, submission: SubmissionId, cx: &mut Context<Self>) {
        let Some(turn) = &self.predictions.turn else {
            return;
        };
        if turn.submission != submission || turn.evidence.is_some() {
            return;
        }
        let thread = self.thread.read(cx);
        if matches!(
            thread.submission(submission).map(|record| &record.state),
            Some(SubmissionState::Pending | SubmissionState::Accepted { echoed: false, .. })
        ) {
            return;
        }
        if !self.prediction_current(cx) || !thread.is_idle_for_retention() {
            self.dismiss_prediction(false, cx);
            return;
        }
        let Some(evidence) = Evidence::collect(thread, submission).map(Rc::new) else {
            self.dismiss_prediction(false, cx);
            return;
        };
        let policy = &turn.target.policy;
        let effort = policy.effort.unwrap_or_default().as_str();
        let sample = match turn.target.route {
            PredictionMode::Acp | PredictionMode::Claude => None,
            PredictionMode::AcpUnnegotiated => return,
            PredictionMode::Codex => Some(thread.connection().clone().sample_prompt(
                &turn.target.session,
                submission,
                INSTRUCTION.to_owned(),
                effort.to_owned(),
                cx,
            )),
            PredictionMode::Unsupported => {
                let Some(task) = self.independent_prediction(turn, &evidence, effort, cx) else {
                    self.dismiss_prediction(false, cx);
                    return;
                };
                Some(task)
            }
        };
        let Some(turn) = &mut self.predictions.turn else {
            return;
        };
        turn.evidence = Some(evidence.clone());
        if turn.target.route == PredictionMode::Unsupported {
            self.predictions.previous = Some((
                turn.target.clone(),
                self.thread.read(cx).entries().len(),
                evidence,
            ));
        }
        if let Some(sample) = sample {
            turn.task = Some(cx.spawn(async move |this, cx| {
                let result = sample
                    .with_timeout(SAMPLE_TIMEOUT, cx.background_executor())
                    .await
                    .ok()
                    .flatten();
                this.update(cx, |this, cx| {
                    if let Some(usage) = result.as_ref().and_then(|sample| sample.usage) {
                        let reported = [
                            usage.input_tokens,
                            usage.output_tokens,
                            usage.cache_creation_input_tokens,
                            usage.cache_read_input_tokens,
                        ]
                        .into_iter()
                        .try_fold(this.predictions.reported_tokens, u64::checked_add);
                        if let Some(total) = reported {
                            this.predictions.reported_tokens = total;
                            cx.notify();
                        }
                    }
                    if !this
                        .predictions
                        .turn
                        .as_ref()
                        .is_some_and(|turn| turn.submission == submission)
                    {
                        return;
                    }
                    this.offer_prediction(result.and_then(|sample| sample.text), cx);
                })
                .ok();
            }));
        } else if let Some(early) = turn.candidate.take() {
            self.offer_prediction(Some(early), cx);
        } else {
            self.expire_prediction(SAMPLE_TIMEOUT, cx);
        }
    }

    fn independent_prediction(
        &self,
        turn: &Turn,
        evidence: &Evidence,
        effort: &str,
        cx: &mut Context<Self>,
    ) -> Option<Task<Option<PromptSample>>> {
        if !self.thread.read(cx).project().read(cx).is_local()
            || turn.target.policy.fallback != Some(true)
        {
            return None;
        }
        let (model, provider) =
            enhancer::resolve_model(turn.target.policy.model.as_ref(), cx).ok()?;
        let request = evidence.request(turn.previous.as_deref(), &model, effort)?;
        let account = provider.quota_generation(cx);
        Some(cx.spawn(async move |this, cx| {
            let eligible = |this: &Self, cx: &Context<Self>| {
                this.prediction_current(cx)
                    && provider.is_authenticated(cx)
                    && provider.quota_generation(cx) == account
                    && LanguageModelRegistry::read_global(cx)
                        .provider(&model.provider_id())
                        .is_some_and(|current| Arc::ptr_eq(&current, &provider))
            };
            if !this.update(cx, |this, cx| eligible(this, cx)).ok()? {
                return None;
            }
            let mut stream = provider.stream_completion(&model, request, cx).await.ok()?;
            let mut output = String::new();
            let mut complete = false;
            let mut usage: Option<language_model::TokenUsage> = None;
            while let Some(event) = stream.next().await {
                let Ok(event) = event else {
                    return Some(PromptSample { text: None, usage });
                };
                match event {
                    Event::Text(delta)
                        if !complete && output.len().saturating_add(delta.len()) <= 1200 =>
                    {
                        output.push_str(&delta)
                    }
                    Event::Stop(StopReason::EndTurn) if !complete => complete = true,
                    Event::UsageUpdate(tokens) => {
                        // Streaming providers can report input and output in separate
                        // cumulative updates, just as they do for a main turn.
                        let total = usage.get_or_insert_default();
                        total.input_tokens = total.input_tokens.max(tokens.input_tokens);
                        total.output_tokens = total.output_tokens.max(tokens.output_tokens);
                        total.cache_read_input_tokens = total
                            .cache_read_input_tokens
                            .max(tokens.cache_read_input_tokens);
                        total.cache_creation_input_tokens = total
                            .cache_creation_input_tokens
                            .max(tokens.cache_creation_input_tokens);
                    }
                    Event::Text(_)
                    | Event::Stop(_)
                    | Event::ToolUse(_)
                    | Event::ToolUseJsonParseError { .. } => {
                        return Some(PromptSample { text: None, usage });
                    }
                    _ => {}
                }
            }
            let valid = complete && this.update(cx, |this, cx| eligible(this, cx)).ok()?;
            Some(PromptSample {
                text: valid.then_some(output),
                usage,
            })
        }))
    }

    pub(super) fn receive_prediction(
        &mut self,
        update: &PromptSuggestionUpdate,
        cx: &mut Context<Self>,
    ) {
        let Some(turn) = &mut self.predictions.turn else {
            return;
        };
        if turn.submission != update.submission
            || !matches!(
                turn.target.route,
                PredictionMode::Acp | PredictionMode::Claude
            )
        {
            return;
        }
        if turn.evidence.is_none() {
            // ACP has no turn identifier. A crossed notification before this
            // submission has an answer must not be relabelled as its follow-up.
            if turn.target.route == PredictionMode::Acp && update.text.is_some() {
                let entries = self.thread.read(cx).entries();
                let replied = entries.get(turn.first_entry..).is_some_and(|recent| {
                    recent
                        .iter()
                        .rev()
                        .take(64)
                        .take_while(|entry| entry.user_message().is_none())
                        .any(|entry| {
                            let AgentThreadEntry::AssistantMessage(answer) = entry else {
                                return false;
                            };
                            !answer.indented
                                && !answer.is_subagent_output
                                && answer.chunks.iter().rev().take(256).any(|chunk| {
                                    matches!(chunk, AssistantMessageChunk::Message { .. })
                                })
                        })
                });
                if !replied {
                    return;
                }
            }
            turn.candidate = update.text.clone();
        } else {
            self.offer_prediction(update.text.clone(), cx);
        }
    }

    fn offer_prediction(&mut self, text: Option<String>, cx: &mut Context<Self>) {
        if !self.prediction_current(cx) {
            self.dismiss_prediction(false, cx);
            return;
        }
        let Some(turn) = &mut self.predictions.turn else {
            return;
        };
        turn.offer = text
            .and_then(|text| {
                turn.evidence
                    .as_ref()?
                    .filter(turn.previous.as_deref(), &text)
            })
            .map(Into::into);
        if turn.offer.is_some() {
            self.expire_prediction(OFFER_LIFETIME, cx);
        } else if turn.target.route == PredictionMode::Acp {
            self.expire_prediction(SAMPLE_TIMEOUT, cx);
        } else {
            self.dismiss_prediction(false, cx);
        }
        cx.notify();
    }

    fn expire_prediction(&mut self, duration: Duration, cx: &mut Context<Self>) {
        let Some(turn) = &mut self.predictions.turn else {
            return;
        };
        let submission = turn.submission;
        turn.task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(duration).await;
            this.update(cx, |this, cx| {
                if this
                    .predictions
                    .turn
                    .as_ref()
                    .is_some_and(|turn| turn.submission == submission)
                {
                    this.dismiss_prediction(true, cx);
                }
            })
            .ok();
        }));
    }

    pub(super) fn dismiss_prediction(&mut self, ignored: bool, cx: &mut Context<Self>) -> bool {
        let Some(turn) = self.predictions.turn.take() else {
            return false;
        };
        let visible = turn.offer.is_some();
        if ignored && visible {
            self.predictions.frequency.ignore();
        }
        cx.notify();
        visible
    }

    pub(super) fn sync_prediction_placeholder(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self
            .predictions
            .turn
            .as_ref()
            .is_some_and(|turn| turn.evidence.is_some())
            && !self.prediction_current(cx)
        {
            self.dismiss_prediction(false, cx);
        }
        let offer = self
            .predictions
            .turn
            .as_ref()
            .and_then(|turn| turn.offer.clone());
        if self.message_editor.read(cx).prediction() != offer.as_ref() {
            self.message_editor
                .update(cx, |editor, cx| editor.set_prediction(offer, window, cx));
        }
    }

    pub(super) fn accept_prediction(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(offer) = self
            .predictions
            .turn
            .as_ref()
            .and_then(|turn| turn.offer.clone())
        else {
            return;
        };
        let editor = self.message_editor.read(cx);
        if editor.prediction() != Some(&offer)
            || !editor.editor().read(cx).is_focused(window)
            || !self.prediction_current(cx)
        {
            self.dismiss_prediction(false, cx);
            return;
        }
        cx.stop_propagation();
        self.dismiss_prediction(false, cx);
        self.predictions.frequency = Frequency::default();
        self.message_editor.update(cx, |editor, cx| {
            editor.set_prediction(None, window, cx);
            editor.insert_text(&offer, window, cx);
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[gpui::test]
    async fn hiding_the_transcript_stops_in_flight_composer_requests(
        cx: &mut gpui::TestAppContext,
    ) {
        use agent_client_protocol::v1::schema as acp;
        crate::conversation_view::tests::init_test(cx);
        let fs = fs::FakeFs::new(cx.executor());
        let provider = cx.update(|cx| {
            ide_ai::ThreadStore::init_global(cx);
            <dyn fs::Fs>::set_global(fs.clone(), cx);
            LanguageModelRegistry::test(cx)
        });
        let model = provider.model("draft-only");
        let root = Path::new(util::path!("/project"));
        fs.insert_tree(root, serde_json::json!({"test.txt":"example"}))
            .await;
        let project = Project::test(fs, [root], cx).await;
        crate::message_editor::context::trust_for_test(&project, cx);
        let (multi, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let workspace = multi.read_with(cx, |multi, _| multi.workspace().clone());
        let panel = workspace.update_in(cx, |workspace, window, cx| {
            let panel = cx.new(|cx| AgentPanel::test_new(workspace, window, cx));
            workspace.add_panel(panel.clone(), window, cx);
            workspace.set_agent_mode(true, window, cx);
            panel
        });
        let connection = acp_thread::StubAgentConnection::new();
        crate::test_support::open_thread_with_connection(&panel, connection.clone(), cx);
        cx.update(|_, cx| {
            let mut settings = AgentSettings::get_global(cx).clone();
            let selection = settings::LanguageModelSelection {
                provider: model.provider_id().0.to_string().into(),
                model: model.id().0.to_string(),
                enable_thinking: false,
                effort: None,
                speed: None,
            };
            settings.prompt_enhancer_model = Some(selection.clone());
            settings.prompt_predictions.enabled = Some(true);
            settings.prompt_predictions.fallback = Some(true);
            settings.prompt_predictions.model = Some(selection);
            AgentSettings::override_global(settings, cx);
        });
        cx.run_until_parked();
        let view = panel.read_with(cx, |panel, cx| panel.active_thread_view(cx).expect("chat"));
        for prediction in [true, false] {
            connection.set_next_prompt_updates(vec![acp::SessionUpdate::AgentMessageChunk(
                acp::ContentChunk::new(
                    "The settings API is fixed. One migration still needs testing.".into(),
                ),
            )]);
            crate::test_support::type_draft_prompt(&panel, "Check the remaining migration", cx);
            view.update_in(cx, |view, window, cx| {
                if prediction {
                    view.send(window, cx);
                } else {
                    view.enhance_prompt(window, cx);
                }
            });
            cx.run_until_parked();
            let request = provider
                .pending_completions_for(&model)
                .pop()
                .expect("independent request");
            assert!(!provider.is_stream_closed(&model, &request));
            view.update(cx, |view, cx| {
                view.set_transcript_hidden(true, cx);
                view.set_transcript_hidden(false, cx);
            });
            cx.run_until_parked();
            assert!(
                provider.is_stream_closed(&model, &request),
                "prediction={prediction}"
            );
            provider.end_stream(&model, &request);
            view.read_with(cx, |view, cx| {
                assert!(view.predictions.turn.is_none());
                assert!(view.message_editor.read(cx).prediction().is_none());
                if !prediction {
                    assert_eq!(
                        view.message_editor.read(cx).text(cx),
                        "Check the remaining migration"
                    );
                }
            });
        }
    }

    #[test]
    fn prediction_frequency_recovers_after_skips() {
        let mut frequency = Frequency::default();
        for _ in 0..3 {
            assert!(frequency.allow(true));
            frequency.ignore();
        }
        assert!(!frequency.allow(true));
        assert!(frequency.allow(true));
        frequency.ignore();
        assert!(frequency.allow(false));
        assert_eq!(frequency.ignored, 0);
    }
}
