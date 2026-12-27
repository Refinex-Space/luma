mod context;

use super::*;
use crate::message_editor::EnhancementDraft;
use futures::StreamExt as _;
use gpui::FutureExt as _;
use ide_ai::prompt_enhancer::{Enhancement, EnhancementError, MAX_DRAFT_BYTES, MAX_RESPONSE_BYTES};
use language_model::{
    LanguageModelCompletionError, LanguageModelCompletionEvent as Event,
    LanguageModelCompletionStream, StopReason,
};
use settings::LanguageModelSelection;
use workspace::MultiWorkspaceEvent;

#[derive(Default)]
pub(in crate::conversation_view) struct Enhancer {
    pending: Option<Pending>,
    feedback: Option<Feedback>,
}

struct Pending {
    draft: EnhancementDraft,
    _task: Task<()>,
    _subscriptions: Vec<Subscription>,
}

enum Feedback {
    Changed {
        original: String,
        applied: EnhancementDraft,
    },
    Unchanged,
    Error(Failure),
}

#[derive(Debug, PartialEq, Eq, Clone)]
pub(super) enum Failure {
    Configure,
    Disabled,
    Draft,
    Sensitive,
    TooLong,
    Invalid,
    Incomplete,
    ChangedIntent,
    ResponseTooLong,
    SensitiveResponse,
    Request,
    Provider(String),
    Timeout,
}

impl From<EnhancementError> for Failure {
    fn from(error: EnhancementError) -> Self {
        match error {
            EnhancementError::Sensitive => Self::Sensitive,
            EnhancementError::TooLong => Self::TooLong,
            EnhancementError::Invalid => Self::Invalid,
            EnhancementError::Unsafe => Self::ChangedIntent,
        }
    }
}

impl Failure {
    fn message(&self) -> &str {
        match self {
            Self::Configure => ui::t("Choose an available model for prompt enhancement."),
            Self::Disabled => ui::t("AI features are disabled."),
            Self::Draft => ui::t("Finish typing or add text to enhance this draft."),
            Self::Sensitive => ui::t("Remove sensitive information before enhancing."),
            Self::TooLong => ui::t("Shorten the draft and try again."),
            Self::Invalid => ui::t("The model returned an unexpected format. Original kept."),
            Self::Incomplete => ui::t("The model did not finish the rewrite. Original kept."),
            Self::ChangedIntent => {
                ui::t("The rewrite may change the request or its references. Original kept.")
            }
            Self::ResponseTooLong => ui::t("The rewrite was too long. Original kept."),
            Self::SensitiveResponse => {
                ui::t("The rewrite may contain sensitive information. Original kept.")
            }
            Self::Request => ui::t("Enhancement failed. Check the model connection."),
            Self::Provider(message) => message,
            Self::Timeout => ui::t("Enhancement timed out. Original kept."),
        }
    }

    fn provider(error: LanguageModelCompletionError) -> Self {
        match error {
            LanguageModelCompletionError::ProviderRejection {
                category: language_model::ProviderErrorCategory::PromptTooLarge { .. },
                ..
            } => Self::TooLong,
            // Transport errors can contain the request URL or the body. Only
            // display bounded provider messages and structured account failures.
            LanguageModelCompletionError::Other(_)
            | LanguageModelCompletionError::HttpSend { .. } => Self::Request,
            error => {
                let message = error.to_string();
                if message.len() <= 512
                    && !message.trim().is_empty()
                    && crate::resources::safe(&message)
                {
                    Self::Provider(message)
                } else {
                    Self::Request
                }
            }
        }
    }
}

type ModelKey = (LanguageModelProviderId, LanguageModelId);

fn configured_key(selection: &LanguageModelSelection) -> ModelKey {
    (
        LanguageModelProviderId(selection.provider.0.clone().into()),
        LanguageModelId::from(selection.model.clone()),
    )
}

pub(super) fn resolve_model(
    configured: Option<&LanguageModelSelection>,
    cx: &App,
) -> Result<(LanguageModel, Arc<dyn LanguageModelProvider>), Failure> {
    let (provider_id, id) = configured.map(configured_key).ok_or(Failure::Configure)?;
    // The registry's default can fall back to a different authenticated provider.
    let provider = LanguageModelRegistry::read_global(cx)
        .provider(&provider_id)
        .filter(|provider| provider.is_authenticated(cx))
        .ok_or(Failure::Configure)?;
    let model = provider
        .provided_models(cx)
        .into_iter()
        .find(|model| {
            model.id == id && model.provider_id == provider_id && model.is_disabled().is_none()
        })
        .ok_or(Failure::Configure)?;
    Ok((model, provider))
}

async fn read_reply(
    enhancement: &Enhancement,
    mut stream: LanguageModelCompletionStream,
) -> Result<Option<String>, Failure> {
    let mut output = String::new();
    let mut finished = false;
    let mut commentary = false;
    let mut received = 0usize;
    while let Some(event) = stream.next().await {
        match event.map_err(Failure::provider)? {
            // Responses streams use Text for both progress and the final JSON.
            // Never search unlabelled prose for a JSON fragment.
            Event::StartMessage { .. } => commentary = false,
            Event::ReasoningDetails(details) => match details.get("phase").and_then(|v| v.as_str())
            {
                Some("commentary") => commentary = true,
                Some("final_answer") => commentary = false,
                _ => {}
            },
            Event::Text(text) if !finished => {
                received = received.saturating_add(text.len());
                if received > MAX_RESPONSE_BYTES {
                    return Err(Failure::ResponseTooLong);
                }
                if !commentary {
                    output.push_str(&text);
                }
            }
            Event::Stop(StopReason::EndTurn) if !finished => finished = true,
            Event::Stop(StopReason::MaxTokens) => return Err(Failure::Incomplete),
            Event::Stop(_)
            | Event::Text(_)
            | Event::ToolUse(_)
            | Event::ToolUseJsonParseError { .. } => return Err(Failure::Invalid),
            _ => {}
        }
    }
    if !finished || output.trim().is_empty() {
        return Err(Failure::Incomplete);
    }
    // An oversized or sensitive response says nothing about the original draft.
    enhancement.parse(&output).map_err(|error| match error {
        EnhancementError::TooLong => Failure::ResponseTooLong,
        EnhancementError::Sensitive => Failure::SensitiveResponse,
        other => other.into(),
    })
}

#[derive(PartialEq)]
struct Target {
    external: Option<String>,
    mode: Option<String>,
    setting: Option<LanguageModelSelection>,
    context: bool,
}

impl ThreadView {
    fn enhancement_target(&self, cx: &App) -> Target {
        let selected = |category| {
            self.config_options_view
                .as_ref()
                .and_then(|view| view.read(cx).selected_id(category))
        };
        let settings = AgentSettings::get_global(cx);
        let external = selected(acp_v2::SessionConfigOptionCategory::Model)
            .or_else(|| self.current_model_id(cx));
        Target {
            external,
            mode: selected(acp_v2::SessionConfigOptionCategory::Mode)
                .or_else(|| self.current_mode_id(cx).map(|mode| mode.to_string())),
            setting: settings.prompt_enhancer_model.clone(),
            context: settings.prompt_enhancer_context,
        }
    }

    pub(super) fn owns_composer(&self, cx: &Context<Self>) -> bool {
        if self.motion.hidden {
            return false;
        }
        let Some(workspace) = self.workspace.upgrade() else {
            return false;
        };
        let workspace_ref = workspace.read(cx);
        if let Some(multi) = workspace_ref
            .multi_workspace()
            .and_then(|multi| multi.upgrade())
            && multi.read(cx).workspace() != &workspace
        {
            return false;
        }
        let Some(server) = self.server_view.upgrade() else {
            return false;
        };
        let conversation = server.read(cx);
        workspace_ref.project() == self.thread.read(cx).project()
            && !self.thread.read(cx).is_observation_closed()
            && conversation
                .as_connected()
                .is_some_and(|state| state.auth_state.is_ok())
            && conversation
                .active_thread()
                .is_some_and(|active| active.entity_id() == cx.entity_id())
            && workspace_ref
                .panel::<AgentPanel>(cx)
                .is_none_or(|panel| panel.read(cx).visible_conversation_view() == Some(&server))
    }

    pub(crate) fn cancel_enhancement(&mut self, cx: &mut Context<Self>) -> bool {
        self.stop(cx)
    }

    pub(super) fn invalidate_enhancement(&mut self, cx: &mut Context<Self>) {
        if self.enhancer.pending.is_some() || self.enhancer.feedback.is_some() {
            self.enhancer.pending.take();
            self.enhancer.feedback = None;
            cx.notify();
        }
    }

    pub(super) fn enhancement_edited(&mut self, cx: &mut Context<Self>) {
        // An edit queued before the click can arrive after the request started.
        if let Some(pending) = &self.enhancer.pending
            && pending.draft.matches(self.message_editor.read(cx), cx)
        {
            return;
        }
        if let Some(Feedback::Changed { applied, .. }) = &self.enhancer.feedback
            && applied.matches(self.message_editor.read(cx), cx)
        {
            return;
        }
        self.invalidate_enhancement(cx);
    }

    pub(crate) fn enhance_prompt(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.cancel_enhancement(cx) {
            return;
        }
        if matches!(&self.enhancer.feedback, Some(Feedback::Changed{applied,..}) if applied.matches(self.message_editor.read(cx),cx))
        {
            return;
        }
        self.enhancer.feedback = None;
        if let Err(error) = self.start_enhancement(window, cx) {
            self.enhancer.feedback = Some(Feedback::Error(error));
        }
        cx.notify();
    }

    fn start_enhancement(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<(), Failure> {
        if !AgentSettings::get_global(cx).enabled(cx) {
            return Err(Failure::Disabled);
        }
        if self.show_external_source_prompt_warning
            || self.is_loading_contents
            || !self.owns_composer(cx)
        {
            return Err(Failure::Draft);
        }
        let draft = self
            .message_editor
            .read(cx)
            .enhancement_draft(cx)
            .ok_or(Failure::Draft)?;
        if draft.text().len() > MAX_DRAFT_BYTES {
            return Err(Failure::TooLong);
        }
        let target = self.enhancement_target(cx);
        let evidence = if target.context {
            context::collect(self, draft.text(), cx)
        } else {
            Vec::new()
        };
        let workspace = self.workspace.upgrade().ok_or(Failure::Draft)?;
        self.enhancer.pending = Some(request_enhancement(
            self.message_editor.clone(),
            workspace,
            target,
            draft,
            evidence,
            window,
            cx,
        )?);
        Ok(())
    }
}

trait EnhancementOwner: Sized + 'static {
    fn target(&self, cx: &App) -> Target;
    fn current(&self, cx: &Context<Self>) -> bool;
    fn enhancer(&mut self) -> &mut Enhancer;

    fn stop(&mut self, cx: &mut Context<Self>) -> bool {
        if self.enhancer().pending.take().is_some() {
            cx.notify();
            true
        } else {
            false
        }
    }
}

impl EnhancementOwner for ThreadView {
    fn target(&self, cx: &App) -> Target {
        self.enhancement_target(cx)
    }
    fn current(&self, cx: &Context<Self>) -> bool {
        !self.show_external_source_prompt_warning
            && !self.is_loading_contents
            && self.owns_composer(cx)
    }
    fn enhancer(&mut self) -> &mut Enhancer {
        &mut self.enhancer
    }
}

impl EnhancementOwner for ConversationView {
    fn target(&self, cx: &App) -> Target {
        Target {
            external: Some(self.connection_key.id().to_string()),
            mode: None,
            setting: AgentSettings::get_global(cx).prompt_enhancer_model.clone(),
            context: false,
        }
    }

    fn current(&self, cx: &Context<Self>) -> bool {
        if self.local_draft.is_none()
            || self.external_draft
            || !matches!(
                self.server_state,
                ServerState::LocalDraft | ServerState::LoadError { .. }
            )
        {
            return false;
        }
        let Some(workspace) = self.workspace.upgrade() else {
            return false;
        };
        let owner = workspace.read(cx);
        owner.project() == &self.project
            && owner
                .multi_workspace()
                .and_then(|multi| multi.upgrade())
                .is_none_or(|multi| multi.read(cx).workspace() == &workspace)
            && owner.panel::<AgentPanel>(cx).is_none_or(|panel| {
                panel
                    .read(cx)
                    .visible_conversation_view()
                    .is_some_and(|view| view.entity_id() == cx.entity_id())
            })
    }

    fn enhancer(&mut self) -> &mut Enhancer {
        &mut self.local_enhancer
    }
}

fn request_enhancement<V: EnhancementOwner>(
    editor: Entity<MessageEditor>,
    workspace: Entity<Workspace>,
    target: Target,
    draft: EnhancementDraft,
    evidence: Vec<String>,
    window: &mut Window,
    cx: &mut Context<V>,
) -> Result<Pending, Failure> {
    let project = workspace.read(cx).project().clone();
    if crate::agent_panel::ai_disabled(project.read(cx), cx) {
        return Err(Failure::Disabled);
    }
    let (model, provider) = resolve_model(target.setting.as_ref(), cx)?;
    // External runtime accounts cannot establish provider identity or grant
    // permission to forward their history to an independent model.
    let enhancement = Enhancement::prepare(draft.text(), &evidence, None)?;
    let mut request = enhancement.request();
    if !model.supports_thinking() {
        request.temperature = Some(0.0);
    }
    if let Some(selection) = &target.setting {
        request.thinking_allowed = selection.enable_thinking && model.supports_thinking();
        request.thinking_effort = selection.effort.clone().filter(|value| {
            model
                .supported_effort_levels
                .iter()
                .any(|level| level.value.as_ref() == value)
        });
    }
    let mut subscriptions = Vec::new();
    if let Some(multi) = workspace
        .read(cx)
        .multi_workspace()
        .and_then(|multi| multi.upgrade())
    {
        subscriptions.push(
            cx.subscribe(&multi, |this, _, event: &MultiWorkspaceEvent, cx| {
                if matches!(event, MultiWorkspaceEvent::ActiveWorkspaceChanged { .. }) {
                    this.stop(cx);
                }
            }),
        );
    }
    if let Some(panel) = workspace.read(cx).panel::<AgentPanel>(cx) {
        subscriptions.push(
            cx.subscribe(&panel, |this, _, event: &AgentPanelEvent, cx| {
                if matches!(event, AgentPanelEvent::ActiveViewChanged) && !this.current(cx) {
                    this.stop(cx);
                }
            }),
        );
    }
    subscriptions.push(cx.observe_global::<SettingsStore>({
        let setting = target.setting.clone();
        let project = project.clone();
        move |this, cx| {
            let settings = AgentSettings::get_global(cx);
            if !settings.enabled(cx)
                || crate::agent_panel::ai_disabled(project.read(cx), cx)
                || settings.prompt_enhancer_model != setting
            {
                this.stop(cx);
            }
        }
    }));
    subscriptions.push(cx.subscribe(&editor, |this, editor, event, cx| {
        if matches!(event, MessageEditorEvent::Cancel)
            || (matches!(event, MessageEditorEvent::Edited)
                && this
                    .enhancer()
                    .pending
                    .as_ref()
                    .is_some_and(|pending| !pending.draft.matches(editor.read(cx), cx)))
        {
            this.stop(cx);
        }
    }));
    let provider_id = model.provider_id();
    let login = provider.quota_generation(cx);
    subscriptions.push(cx.subscribe(
        &LanguageModelRegistry::global(cx),
        move |this, registry, event, cx| {
            // A subscription token refresh also publishes ProviderStateChanged.
            // Without a login revision a change could still mean a new account.
            match event {
                language_model::Event::RemovedProvider(id) if id == &provider_id => {}
                language_model::Event::ProviderStateChanged(id) if id == &provider_id => {
                    if login.is_some()
                        && registry.read(cx).provider(id).is_some_and(|current| {
                            current.quota_generation(cx) == login && current.is_authenticated(cx)
                        })
                    {
                        return;
                    }
                }
                _ => return,
            }
            this.stop(cx);
        },
    ));
    let pending_draft = draft.clone();
    let task = cx.spawn_in(window, async move |this, cx| {
        let ready = this.update(cx, |this, cx| {
            let valid = this.current(cx)
                && !crate::agent_panel::ai_disabled(project.read(cx), cx)
                && this.target(cx) == target
                && draft.matches(editor.read(cx), cx)
                && AgentSettings::get_global(cx).enabled(cx)
                && provider.quota_generation(cx) == login
                && resolve_model(target.setting.as_ref(), cx).is_ok_and(|(selected, current)| {
                    Arc::ptr_eq(&current, &provider)
                        && selected.upstream_provider_id() == model.upstream_provider_id()
                });
            if !valid {
                this.stop(cx);
            }
            valid
        });
        if !matches!(ready, Ok(true)) {
            return;
        }
        let response = async {
            let stream = provider
                .stream_completion(&model, request, cx)
                .await
                .map_err(Failure::provider)?;
            read_reply(&enhancement, stream).await
        }
        .with_timeout(Duration::from_secs(35), cx.background_executor())
        .await
        .unwrap_or(Err(Failure::Timeout));
        this.update_in(cx, |this, window, cx| {
            let Some(pending) = this.enhancer().pending.take() else {
                return;
            };
            cx.notify();
            if !this.current(cx)
                || crate::agent_panel::ai_disabled(project.read(cx), cx)
                || !AgentSettings::get_global(cx).enabled(cx)
                || target != this.target(cx)
                || !draft.matches(editor.read(cx), cx)
            {
                return;
            }
            if provider.quota_generation(cx) != login
                || !resolve_model(target.setting.as_ref(), cx).is_ok_and(|(selected, current)| {
                    Arc::ptr_eq(&current, &provider)
                        && selected.upstream_provider_id() == model.upstream_provider_id()
                })
            {
                this.enhancer().feedback = Some(Feedback::Error(Failure::Configure));
                return;
            }
            this.enhancer().feedback = Some(match response {
                Ok(Some(replacement)) => {
                    let applied = editor.update(cx, |editor, cx| {
                        if !editor.apply_enhancement(&draft, &replacement, window, cx) {
                            return None;
                        }
                        editor.enhancement_draft(cx)
                    });
                    match applied {
                        Some(applied) => Feedback::Changed {
                            original: draft.text().to_owned(),
                            applied,
                        },
                        None => Feedback::Error(Failure::Draft),
                    }
                }
                Ok(None) => Feedback::Unchanged,
                Err(error) => Feedback::Error(error),
            });
            drop(pending);
        })
        .ok();
    });
    Ok(Pending {
        draft: pending_draft,
        _task: task,
        _subscriptions: subscriptions,
    })
}

impl ConversationView {
    pub(crate) fn cancel_local_enhancement(&mut self, cx: &mut Context<Self>) -> bool {
        self.stop(cx)
    }

    pub(crate) fn enhance_local_prompt(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.cancel_local_enhancement(cx) {
            return;
        }
        if let Some(Feedback::Changed { applied, .. }) = self.local_enhancer.feedback.as_ref()
            && self
                .local_draft
                .as_ref()
                .is_some_and(|editor| applied.matches(editor.read(cx), cx))
        {
            return;
        }
        self.local_enhancer.feedback = None;
        let result = (|| {
            if !AgentSettings::get_global(cx).enabled(cx) {
                return Err(Failure::Disabled);
            }
            if !self.current(cx) {
                return Err(Failure::Draft);
            }
            let editor = self.local_draft.clone().ok_or(Failure::Draft)?;
            let workspace = self.workspace.upgrade().ok_or(Failure::Draft)?;
            let draft = editor
                .read(cx)
                .enhancement_draft(cx)
                .ok_or(Failure::Draft)?;
            request_enhancement(
                editor,
                workspace,
                self.target(cx),
                draft,
                Vec::new(),
                window,
                cx,
            )
        })();
        match result {
            Ok(pending) => self.local_enhancer.pending = Some(pending),
            Err(error) => self.local_enhancer.feedback = Some(Feedback::Error(error)),
        }
        cx.notify();
    }

    pub(crate) fn restore_local_prompt(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(editor) = &self.local_draft
            && let Some(Feedback::Changed { original, applied }) =
                self.local_enhancer.feedback.take()
        {
            if !editor.update(cx, |editor, cx| {
                editor.apply_enhancement(&applied, &original, window, cx)
            }) {
                self.local_enhancer.feedback = Some(Feedback::Error(Failure::Draft));
            }
            editor.focus_handle(cx).focus(window, cx);
            cx.notify();
        }
    }

    pub(in crate::conversation_view) fn render_local_enhancer(
        &self,
        editor: &Entity<MessageEditor>,
        cx: &Context<Self>,
    ) -> Div {
        let pending = self.local_enhancer.pending.is_some();
        let restored = matches!(&self.local_enhancer.feedback,Some(Feedback::Changed{applied,..}) if applied.matches(editor.read(cx),cx));
        let label = if pending {
            ui::t("Cancel enhancement")
        } else if restored {
            ui::t("Restore original")
        } else {
            ui::t("Enhance Prompt")
        };
        let model = AgentSettings::get_global(cx).prompt_enhancer_model.as_ref();
        let hint = match (&self.local_enhancer.feedback, model) {
            (Some(Feedback::Error(error)), _) => Some(error.message()),
            (Some(Feedback::Unchanged), _) => Some(ui::t("Already clear. Original kept.")),
            _ => None,
        };
        let tooltip = model.map_or_else(
            || ui::t("Choose an available model for prompt enhancement.").to_owned(),
            |setting| {
                format!(
                    "{} / {} · {}",
                    setting.provider.0,
                    setting.model,
                    ui::t("Only the draft text is shared. Provider charges may apply.")
                )
            },
        );
        h_flex()
            .min_w_0()
            .gap_1()
            .flex_wrap()
            .when_some(hint, |row, hint| {
                row.child(
                    Label::new(hint.to_owned())
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                )
            })
            .when(
                model.is_none()
                    || matches!(
                        self.local_enhancer.feedback,
                        Some(Feedback::Error(
                            Failure::Configure
                                | Failure::Request
                                | Failure::Provider(_)
                                | Failure::Timeout
                        ))
                    ),
                |row| {
                    row.child(
                        Button::new("local-model-settings", ui::t("Choose a model"))
                            .label_size(LabelSize::Small)
                            .on_click(|_, window, cx| {
                                window.dispatch_action(
                                    Box::new(zed_actions::OpenSettingsAt {
                                        path: "agent.prompt_enhancer_model".into(),
                                        target: None,
                                    }),
                                    cx,
                                )
                            }),
                    )
                },
            )
            .child(
                div()
                    .debug_selector(|| "enhance-local-prompt".into())
                    .child(
                        Button::new("enhance-local-prompt", label)
                            .label_size(LabelSize::Small)
                            .tab_index(0isize)
                            .tooltip(Tooltip::text(tooltip))
                            .start_icon(
                                Icon::new(if pending {
                                    IconName::Stop
                                } else if restored {
                                    IconName::Undo
                                } else {
                                    IconName::AgentMagic
                                })
                                .size(IconSize::Small),
                            )
                            .disabled(
                                !pending
                                    && (editor.read(cx).is_empty(cx)
                                        || editor.read(cx).editor().read(cx).read_only(cx)
                                        || self.external_draft),
                            )
                            .on_click(cx.listener(move |this, _, window, cx| {
                                if restored {
                                    this.restore_local_prompt(window, cx);
                                } else {
                                    this.enhance_local_prompt(window, cx);
                                }
                            })),
                    ),
            )
    }
}

impl ThreadView {
    pub(crate) fn restore_prompt(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(Feedback::Changed { original, applied }) = self.enhancer.feedback.take() {
            if !self.message_editor.update(cx, |editor, cx| {
                editor.apply_enhancement(&applied, &original, window, cx)
            }) {
                self.enhancer.feedback = Some(Feedback::Error(Failure::Draft));
            }
            self.message_editor.focus_handle(cx).focus(window, cx);
            cx.notify();
        }
    }
}

impl ThreadView {
    pub(super) fn render_enhance_button(&self, cx: &Context<Self>) -> impl IntoElement {
        let pending = self.enhancer.pending.is_some();
        let applied = matches!(self.enhancer.feedback, Some(Feedback::Changed { .. }));
        let editor = self.message_editor.read(cx);
        let disabled = !pending
            && (applied
                || editor.is_empty(cx)
                || editor.editor().read(cx).read_only(cx)
                || self.show_external_source_prompt_warning
                || self.is_loading_contents);
        let label = if pending {
            ui::t("Cancel enhancement")
        } else if applied {
            ui::t("Prompt enhanced")
        } else {
            ui::t("Enhance Prompt")
        };
        let view = cx.weak_entity();
        div().debug_selector(|| "enhance-prompt".into()).child(
            IconButton::new(
                "enhance-prompt",
                if pending {
                    IconName::Stop
                } else {
                    IconName::AgentMagic
                },
            )
            .size(ButtonSize::Medium)
            .width(rems_from_px(28_f32))
            .icon_size(IconSize::Medium)
            .icon_color(if pending { Color::Accent } else { Color::Muted })
            .disabled(disabled)
            .aria_label(label)
            .tab_index(0isize)
            .tooltip(move |window, cx| {
                let model = view.upgrade().and_then(|_| {
                    resolve_model(
                        AgentSettings::get_global(cx).prompt_enhancer_model.as_ref(),
                        cx,
                    )
                    .ok()
                });
                if pending || applied {
                    return Tooltip::text(label)(window, cx);
                }
                let text = match model {
                    Some((model, _)) => {
                        format!("{} · {} / {}", label, model.provider_name.0, model.name.0)
                    }
                    None => format!("{} · {}", label, ui::t("Choose a model")),
                };
                Tooltip::text(text)(window, cx)
            })
            .on_click(cx.listener(|this, _, window, cx| {
                this.message_editor.focus_handle(cx).focus(window, cx);
                this.enhance_prompt(window, cx)
            })),
        )
    }

    pub(super) fn render_enhancement_notice(&self, cx: &Context<Self>) -> Option<AnyElement> {
        let pending = self.enhancer.pending.is_some();
        let (label, icon, color) = if pending {
            (
                ui::t("Enhancing prompt…"),
                IconName::LoadCircle,
                Color::Accent,
            )
        } else {
            match self.enhancer.feedback.as_ref()? {
                Feedback::Changed { .. } => {
                    (ui::t("Prompt enhanced"), IconName::Check, Color::Success)
                }
                Feedback::Unchanged => (
                    ui::t("Already clear. Original kept."),
                    IconName::Check,
                    Color::Muted,
                ),
                Feedback::Error(error) => (error.message(), IconName::Info, Color::Warning),
            }
        };
        Some(
            h_flex()
                .w_full()
                .min_w_0()
                .gap_1()
                .flex_wrap()
                .child(
                    Icon::new(icon)
                        .color(color)
                        .size(IconSize::Small)
                        .map(|icon| {
                            if pending {
                                icon.with_rotate_animation(2).into_any_element()
                            } else {
                                icon.into_any_element()
                            }
                        }),
                )
                .child(
                    div().flex_1().min_w_0().child(
                        Label::new(label.to_owned())
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                    ),
                )
                .when(
                    matches!(self.enhancer.feedback, Some(Feedback::Changed { .. })),
                    |row| {
                        row.child(
                            Button::new("restore-prompt", ui::t("Restore original"))
                                .start_icon(Icon::new(IconName::Undo).size(IconSize::Small))
                                .label_size(LabelSize::Small)
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.restore_prompt(window, cx)
                                })),
                        )
                    },
                )
                .when(
                    matches!(
                        self.enhancer.feedback,
                        Some(Feedback::Error(
                            Failure::Configure
                                | Failure::Provider(_)
                                | Failure::Request
                                | Failure::Timeout
                                | Failure::Invalid
                                | Failure::Incomplete
                                | Failure::ChangedIntent
                                | Failure::ResponseTooLong
                                | Failure::SensitiveResponse
                        ))
                    ),
                    |row| {
                        row.child(self.enhancement_picker(
                            "configure-enhancer",
                            ui::t("Choose a model").into(),
                            cx,
                        ))
                    },
                )
                .when(!pending, |row| {
                    row.child(
                        IconButton::new("dismiss-enhancement", IconName::Close)
                            .icon_size(IconSize::Small)
                            .tooltip(Tooltip::text(ui::t("Dismiss")))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.enhancer.feedback = None;
                                cx.notify();
                            })),
                    )
                })
                .into_any_element(),
        )
    }

    fn enhancement_picker(
        &self,
        id: &'static str,
        label: SharedString,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let focus = self.message_editor.focus_handle(cx);
        let view = cx.weak_entity();
        let workspace = self.workspace.clone();
        PopoverMenu::new(id)
            .anchor(gpui::Anchor::BottomRight)
            .trigger(
                Button::new(id, label)
                    .label_size(LabelSize::Small)
                    .end_icon(Icon::new(IconName::ChevronDown).size(IconSize::XSmall)),
            )
            .menu(move |window, cx| {
                let fs = workspace.upgrade()?.read(cx).app_state().fs.clone();
                let favorites_fs = fs.clone();
                let view = view.clone();
                Some(cx.new(|cx| {
                    language_model_selector::language_model_picker(
                        |cx| {
                            resolve_model(
                                AgentSettings::get_global(cx).prompt_enhancer_model.as_ref(),
                                cx,
                            )
                            .ok()
                            .map(|(model, _)| model)
                        },
                        move |model, cx| {
                            settings::update_settings_file(fs.clone(), cx, move |settings, _| {
                                settings.agent.get_or_insert_default().prompt_enhancer_model =
                                    Some(LanguageModelSelection {
                                        provider: model.provider_id.0.to_string().into(),
                                        model: model.id.0.to_string(),
                                        enable_thinking: false,
                                        effort: None,
                                        speed: None,
                                    });
                            });
                            if let Some(view) = view.upgrade() {
                                view.update(cx, |view, cx| view.invalidate_enhancement(cx));
                            }
                        },
                        move |model, favorite, cx| {
                            language_model_selector::toggle_in_settings(
                                model,
                                favorite,
                                favorites_fs.clone(),
                                cx,
                            )
                        },
                        true,
                        focus.clone(),
                        window,
                        cx,
                    )
                }))
            })
    }

    pub(super) fn render_enhancement_settings(&self, cx: &Context<Self>) -> impl IntoElement {
        let selected = AgentSettings::get_global(cx).prompt_enhancer_model.as_ref();
        let label = selected
            .map(|setting| SharedString::from(setting.model.clone()))
            .unwrap_or_else(|| ui::t("Choose a model").into());
        h_flex()
            .w_full()
            .min_w_0()
            .flex_wrap()
            .justify_between()
            .gap_1()
            .child(
                Label::new(ui::t("Enhancement model"))
                    .size(LabelSize::Small)
                    .color(Color::Muted),
            )
            .child(
                h_flex()
                    .min_w_0()
                    .child(self.enhancement_picker("enhancer-model", label, cx))
                    .when(selected.is_some(), |row| {
                        row.child(
                            IconButton::new("reset-enhancer-model", IconName::Undo)
                                .icon_size(IconSize::Small)
                                .tooltip(Tooltip::text(ui::t("Clear enhancement model")))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    let Some(workspace) = this.workspace.upgrade() else {
                                        return;
                                    };
                                    this.invalidate_enhancement(cx);
                                    settings::update_settings_file(
                                        workspace.read(cx).app_state().fs.clone(),
                                        cx,
                                        |settings, _| {
                                            settings
                                                .agent
                                                .get_or_insert_default()
                                                .prompt_enhancer_model = None;
                                        },
                                    );
                                })),
                        )
                    }),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::stream;
    use language_model::fake_provider::FakeLanguageModelProvider;

    fn selection(provider: &str, model: &str) -> LanguageModelSelection {
        LanguageModelSelection {
            provider: provider.to_owned().into(),
            model: model.into(),
            enable_thinking: false,
            effort: None,
            speed: None,
        }
    }

    #[test]
    fn enhancement_preserves_safe_provider_rejections_without_switching_accounts() {
        use language_model::{LanguageModelCompletionError, ProviderErrorCategory};
        for provider in [
            language_model::OPEN_AI_PROVIDER_NAME,
            language_model::ZED_CLOUD_PROVIDER_NAME,
        ] {
            for (category, message) in [
                (
                    ProviderErrorCategory::PaymentRequired,
                    "Insufficient credits. Add credits to your account.",
                ),
                (ProviderErrorCategory::RateLimit, "Try again later"),
                (
                    ProviderErrorCategory::ContentPolicy,
                    "The provider declined this request",
                ),
            ] {
                let error = LanguageModelCompletionError::from_provider_response(
                    provider.clone(),
                    None,
                    None,
                    message.to_owned(),
                    None,
                    category,
                );
                assert_eq!(Failure::provider(error).message(), message);
            }
        }
        for message in ["password: private-example".to_owned(), "x".repeat(513)] {
            let unsafe_error = LanguageModelCompletionError::from_provider_response(
                language_model::OPEN_AI_PROVIDER_NAME,
                None,
                None,
                message,
                None,
                ProviderErrorCategory::Other,
            );
            assert_eq!(Failure::provider(unsafe_error), Failure::Request);
        }
        let retention = LanguageModelCompletionError::DataRetentionConsentRequired {
            model_name: "sample".into(),
        };
        let message = retention.to_string();
        assert_eq!(Failure::provider(retention).message(), message);
    }

    #[gpui::test]
    fn enhancer_does_not_fall_back_to_other_providers(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            let local = LanguageModelRegistry::test(cx);
            let target = local.model("same");
            let other = Arc::new(FakeLanguageModelProvider::new(
                LanguageModelProviderId("other".into()),
                language_model::LanguageModelProviderName("Other".into()),
            ));
            other.model("same");
            LanguageModelRegistry::global(cx).update(cx, |registry, cx| {
                registry.register_provider(other.clone(), cx)
            });
            assert!(resolve_model(None, cx).is_err());
            assert!(resolve_model(Some(&selection("missing", "same")), cx).is_err());
            assert!(resolve_model(Some(&selection("other", "missing")), cx).is_err());
            let (actual, _) =
                resolve_model(Some(&selection(target.provider_id.0.as_ref(), "same")), cx)
                    .expect("selected model");
            assert_eq!(actual.provider_id, target.provider_id);
            let (actual, _) =
                resolve_model(Some(&selection("other", "same")), cx).expect("explicit choice");
            assert_eq!(actual.provider_id, other.id());
            assert!(
                local.pending_completions().is_empty() && other.pending_completions().is_empty()
            );
        });
    }

    #[gpui::test]
    async fn enhancer_uses_only_the_final_message(_cx: &mut gpui::TestAppContext) {
        let draft = Enhancement::prepare("Fix login", &[], None).expect("draft");
        let phase = |phase| Event::ReasoningDetails(serde_json::json!({"phase":phase}));
        let message = |id: &str| Event::StartMessage {
            message_id: id.into(),
        };
        let progress = vec![
            message("progress"),
            phase("commentary"),
            Event::Text(r#"{"prompt":"Fix login with a test."}"#.into()),
            phase("commentary"),
        ];
        let read = |mut events: Vec<Event>| {
            events.push(Event::Stop(StopReason::EndTurn));
            read_reply(&draft, stream::iter(events.into_iter().map(Ok)).boxed())
        };
        let mut events = progress.clone();
        events.extend([
            message("answer"),
            phase("final_answer"),
            Event::Text(r#"{"prompt":"Fix login"#.into()),
            phase("final_answer"),
            Event::Text(r#" and verify retry."}"#.into()),
        ]);
        assert_eq!(
            read(events).await,
            Ok(Some("Fix login and verify retry.".into()))
        );
        assert_eq!(read(progress).await, Err(Failure::Incomplete));
    }

    #[gpui::test]
    async fn enhancer_accepts_only_complete_text_streams(_cx: &mut gpui::TestAppContext) {
        let draft = Enhancement::prepare("Fix the login bug", &[], None).expect("draft");
        let text = || Event::Text(r#"{"prompt":null}"#.into());
        for (events, expected) in [
            (vec![text()], Failure::Incomplete),
            (
                vec![text(), Event::Stop(StopReason::MaxTokens)],
                Failure::Incomplete,
            ),
            (
                vec![text(), Event::Stop(StopReason::Refusal(None))],
                Failure::Invalid,
            ),
            (
                vec![text(), Event::Stop(StopReason::ToolUse)],
                Failure::Invalid,
            ),
            (
                vec![Event::Stop(StopReason::EndTurn), text()],
                Failure::Invalid,
            ),
            (
                vec![
                    Event::Text(
                        serde_json::json!({"prompt": "Fix the login bug ".repeat(20)}).to_string(),
                    ),
                    Event::Stop(StopReason::EndTurn),
                ],
                Failure::ResponseTooLong,
            ),
            (
                vec![
                    Event::Text("x".repeat(MAX_RESPONSE_BYTES + 1)),
                    Event::Stop(StopReason::EndTurn),
                ],
                Failure::ResponseTooLong,
            ),
            (
                vec![
                    Event::Text(r#"{"prompt":"Fix the login bug and deploy"}"#.into()),
                    Event::Stop(StopReason::EndTurn),
                ],
                Failure::ChangedIntent,
            ),
            (
                vec![
                    Event::Text("invalid".into()),
                    Event::Stop(StopReason::EndTurn),
                ],
                Failure::Invalid,
            ),
        ] {
            assert_eq!(
                read_reply(&draft, stream::iter(events.into_iter().map(Ok)).boxed()).await,
                Err(expected)
            );
        }
        assert_eq!(
            read_reply(
                &draft,
                stream::iter([
                    Ok(Event::Text("{\"prompt\":".into())),
                    Ok(Event::Text("null}".into())),
                    Ok(Event::Stop(StopReason::EndTurn))
                ])
                .boxed()
            )
            .await,
            Ok(None)
        );
    }
}
