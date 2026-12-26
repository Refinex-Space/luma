use anyhow::{Result, anyhow};
use credentials_provider::CredentialsProvider;
use futures::future::{BoxFuture, Shared};
use futures::{FutureExt as _, StreamExt as _, TryStreamExt as _};

use gpui::{App, AsyncApp, Context, Entity, SharedString, Task, Window};
use http_client::{HttpClient, StatusCode};
use language_model::{
    AuthenticateError, CompactionResult, FastModeConfirmation, IconOrSvg, InlineDescription,
    LanguageModel, LanguageModelClient, LanguageModelCompletionError,
    LanguageModelCompletionStream, LanguageModelProvider, LanguageModelProviderId,
    LanguageModelProviderName, LanguageModelProviderState, LanguageModelRequest, ModelRateLimiters,
    ProviderSettingsView, unavailable_error,
};
use openai_subscribed::{
    ChatGptModel, PROVIDER_ID, PROVIDER_NAME, State, SubscriptionError, language_model,
};
use std::sync::Arc;
use ui::{ConfiguredApiCard, prelude::*};

fn subscription_description() -> &'static str {
    ui::t(
        "Sign in to use ChatGPT models with Luma Agent. For the Codex runtime, choose Codex · App Server in New Thread.",
    )
}

fn subscription_error_message(error: SubscriptionError) -> &'static str {
    match error {
        SubscriptionError::Http(StatusCode::UNAUTHORIZED)
        | SubscriptionError::SessionExpired
        | SubscriptionError::NoCredentials => ui::t("Sign in to ChatGPT again."),
        SubscriptionError::Http(StatusCode::FORBIDDEN) => {
            ui::t("ChatGPT denied access. Check your subscription.")
        }
        SubscriptionError::Http(StatusCode::TOO_MANY_REQUESTS) => {
            ui::t("Too many ChatGPT requests. Try again later.")
        }
        SubscriptionError::Http(status) if status.is_server_error() => {
            ui::t("ChatGPT is temporarily unavailable. Try again later.")
        }
        SubscriptionError::Http(_) => ui::t("ChatGPT could not complete this request."),
        SubscriptionError::Connection
        | SubscriptionError::TimedOut
        | SubscriptionError::ResponseRead => {
            ui::t("Could not connect to ChatGPT. Check your connection and retry.")
        }
        SubscriptionError::InvalidResponse => {
            ui::t("ChatGPT returned an invalid response. Try again.")
        }
        SubscriptionError::NoVisibleModels => ui::t("ChatGPT returned no available models."),
        SubscriptionError::SignIn => ui::t("ChatGPT sign-in failed. Try again."),
        SubscriptionError::SessionChanged => ui::t("Your ChatGPT account changed. Please retry."),
        SubscriptionError::ReadCredentials => ui::t("Cannot read system credentials"),
        SubscriptionError::SaveCredentials => ui::t("Cannot store system credentials"),
        SubscriptionError::DeleteCredentials => {
            ui::t("Could not remove saved ChatGPT credentials. Retry signing out.")
        }
    }
}

fn translate_completion_error(
    mut error: LanguageModelCompletionError,
) -> LanguageModelCompletionError {
    match &mut error {
        LanguageModelCompletionError::ProviderRejection { message, .. } => {
            *message = ui::t(message).to_owned();
        }
        LanguageModelCompletionError::Other(source) => {
            if let Some(error) = source.downcast_ref::<SubscriptionError>() {
                *source = anyhow!(subscription_error_message(*error));
            }
        }
        _ => {}
    }
    error
}

pub struct OpenAiSubscribedProvider {
    state: Entity<State>,
    request_limiters: ModelRateLimiters,
}

impl OpenAiSubscribedProvider {
    pub fn new(
        http_client: Arc<dyn HttpClient>,
        credentials_provider: Arc<dyn CredentialsProvider>,
        cx: &mut App,
    ) -> Self {
        let state = cx.new(|cx| State::new(http_client, credentials_provider, cx));
        Self {
            state,
            request_limiters: ModelRateLimiters::default(),
        }
    }

    /// The current configuration of `model`, if this provider still offers it.
    fn config(
        &self,
        model: &LanguageModel,
        cx: &App,
    ) -> Result<ChatGptModel, LanguageModelCompletionError> {
        self.state
            .read(cx)
            .available_models()
            .iter()
            .find(|config| config.id() == model.id.0.as_ref())
            .cloned()
            .ok_or_else(|| unavailable_error(model))
    }
}

impl LanguageModelProviderState for OpenAiSubscribedProvider {
    type ObservableEntity = State;

    fn observable_entity(&self) -> Option<Entity<Self::ObservableEntity>> {
        Some(self.state.clone())
    }
}

impl LanguageModelProvider for OpenAiSubscribedProvider {
    fn id(&self) -> LanguageModelProviderId {
        PROVIDER_ID
    }

    fn name(&self) -> LanguageModelProviderName {
        PROVIDER_NAME
    }

    fn icon(&self) -> IconOrSvg {
        IconOrSvg::Icon(IconName::AiOpenAiGptSub)
    }

    fn default_model(&self, cx: &App) -> Option<LanguageModel> {
        self.state
            .read(cx)
            .default_model()
            .map(|model| language_model(&model))
    }

    fn default_fast_model(&self, cx: &App) -> Option<LanguageModel> {
        self.state
            .read(cx)
            .default_fast_model()
            .map(|model| language_model(&model))
    }

    fn provided_models(&self, cx: &App) -> Vec<LanguageModel> {
        self.state
            .read(cx)
            .available_models()
            .iter()
            .map(language_model)
            .collect()
    }

    fn recommended_models(&self, cx: &App) -> Vec<LanguageModel> {
        self.default_model(cx).into_iter().collect()
    }

    fn is_authenticated(&self, cx: &App) -> bool {
        self.state.read(cx).is_authenticated()
    }

    fn quota_generation(&self, cx: &App) -> Option<u64> {
        Some(self.state.read(cx).quota_generation())
    }

    fn account_quota(
        &self,
        cx: &mut App,
    ) -> Task<Result<language_model::AccountQuota, language_model::QuotaError>> {
        use language_model::QuotaError;
        let request = openai_subscribed::account_quota(&self.state, cx);
        cx.spawn(async move |_| {
            request.await.map_err(|error| match error {
                SubscriptionError::Http(StatusCode::UNAUTHORIZED)
                | SubscriptionError::NoCredentials
                | SubscriptionError::SessionExpired => QuotaError::SignInRequired,
                SubscriptionError::TimedOut => QuotaError::TimedOut,
                _ => QuotaError::Unavailable,
            })
        })
    }

    fn authenticate(&self, cx: &mut App) -> Task<Result<(), AuthenticateError>> {
        if self.is_authenticated(cx) {
            return Task::ready(Ok(()));
        }
        let load_task: Option<Shared<_>> = self.state.read(cx).load_task();
        if let Some(load_task) = load_task {
            let weak_state = self.state.downgrade();
            cx.spawn(async move |cx| {
                load_task
                    .await
                    .map_err(|error| AuthenticateError::Other(anyhow!("{error:#}")))?;
                let is_auth = weak_state
                    .read_with(&*cx, |state, _| state.is_authenticated())
                    .map_err(AuthenticateError::Other)?;
                if is_auth {
                    Ok(())
                } else {
                    Err(AuthenticateError::CredentialsNotFound)
                }
            })
        } else {
            Task::ready(Err(AuthenticateError::CredentialsNotFound))
        }
    }

    fn settings_view(&self, cx: &mut App) -> Option<ProviderSettingsView> {
        let is_authenticated = self.state.read(cx).is_authenticated();
        let title = if is_authenticated {
            None
        } else {
            Some(ui::t("Configure ChatGPT").into())
        };
        let description = if is_authenticated {
            None
        } else {
            Some(InlineDescription::Text(subscription_description().into()))
        };

        Some(ProviderSettingsView::Inline(
            language_model::InlineProviderSettings {
                title,
                description,
                create_view: Arc::new({
                    let state = self.state.clone();
                    move |_window, cx| {
                        cx.new(|cx| {
                            cx.observe(&state, |_, _, cx| cx.notify()).detach();
                            ConfigurationView {
                                state: state.clone(),
                                compact: true,
                            }
                        })
                        .into()
                    }
                }),
            },
        ))
    }

    fn authentication_error_message(&self) -> SharedString {
        ui::t("Your ChatGPT session expired. Sign out and sign in again in Settings > AI > LLM Providers.").into()
    }

    fn missing_credentials_error_message(&self) -> SharedString {
        ui::t("Sign in to ChatGPT in Settings > AI > LLM Providers.").into()
    }

    fn fast_mode_confirmation(&self, _cx: &App) -> Option<FastModeConfirmation> {
        Some(FastModeConfirmation {
            title: ui::t("Enable Fast Mode for OpenAI?").into(),
            message: "Fast mode sends requests using OpenAI's Priority processing tier, which \
                targets significantly lower latency than the standard tier and is billed at a \
                premium per-token rate."
                .into(),
        })
    }
}

impl LanguageModelClient for OpenAiSubscribedProvider {
    fn stream_completion(
        &self,
        model: &LanguageModel,
        request: LanguageModelRequest,
        cx: &AsyncApp,
    ) -> BoxFuture<'static, Result<LanguageModelCompletionStream, LanguageModelCompletionError>>
    {
        let config = match cx.update(|cx| self.config(model, cx)) {
            Ok(config) => config,
            Err(error) => return async move { Err(error) }.boxed(),
        };
        let request_limiter = self.request_limiters.for_model(&model.id);
        let stream = openai_subscribed::stream_completion(
            &config,
            &self.state,
            &request_limiter,
            request,
            cx,
        );
        async move {
            Ok(stream
                .await
                .map_err(translate_completion_error)?
                .map_err(translate_completion_error)
                .boxed())
        }
        .boxed()
    }

    fn compact(
        &self,
        model: &LanguageModel,
        request: LanguageModelRequest,
        cx: &AsyncApp,
    ) -> BoxFuture<'static, Result<CompactionResult, LanguageModelCompletionError>> {
        let config = match cx.update(|cx| self.config(model, cx)) {
            Ok(config) => config,
            Err(error) => return async move { Err(error) }.boxed(),
        };
        let request_limiter = self.request_limiters.for_model(&model.id);
        let compaction =
            openai_subscribed::compact(&config, &self.state, &request_limiter, request, cx);
        async move { compaction.await.map_err(translate_completion_error) }.boxed()
    }
}

struct ConfigurationView {
    state: Entity<State>,
    /// When `true`, the description is rendered elsewhere (the settings row's
    /// left column), so it's omitted here to avoid duplication.
    compact: bool,
}

impl Render for ConfigurationView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let state = self.state.read(cx);

        if state.is_authenticated() {
            let label = state
                .email()
                .map(|email| ui::t("Signed in as {}").replace("{}", email))
                .unwrap_or_else(|| ui::t("Signed in").to_string());
            let model_catalog_error = state.model_catalog_error();
            let source = if state.uses_account_models() {
                ui::t("ChatGPT models for Luma Agent")
            } else if model_catalog_error.is_none() {
                ui::t("Using built-in models while loading your account’s list…")
            } else {
                ui::t("Using the built-in model list. Availability may vary.")
            };
            let state_entity = self.state.clone();

            return v_flex()
                .gap_2()
                .child(
                    ConfiguredApiCard::new("openai-subscribed-sign-out", SharedString::from(label))
                        .button_label(ui::t("Sign Out"))
                        .on_click(cx.listener(move |_this, _, _window, cx| {
                            state_entity
                                .update(cx, |state, cx| state.sign_out(cx))
                                .detach_and_log_err(cx);
                        })),
                )
                .child(
                    Label::new(source)
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                )
                .when_some(model_catalog_error, |this, error| {
                    this.child(
                        h_flex()
                            .min_w_0()
                            .flex_wrap()
                            .gap_1()
                            .child(
                                Label::new(subscription_error_message(error))
                                    .size(LabelSize::Small)
                                    .color(Color::Warning),
                            )
                            .child(
                                Button::new("retry-chatgpt-models", ui::t("Refresh Models"))
                                    .size(ButtonSize::Default)
                                    .start_icon(Icon::new(IconName::RotateCw).size(IconSize::Small))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.state
                                            .update(cx, |state, cx| state.retry_model_catalog(cx));
                                    })),
                            ),
                    )
                })
                .into_any_element();
        }

        let last_auth_error = state.last_auth_error();
        let provider_state = self.state.clone();
        let cancel_provider_state = self.state.clone();

        let is_signing_in = state.is_signing_in();
        let is_sign_in_cancellable = state.is_sign_in_cancellable();
        let button_label = if is_signing_in {
            ui::t("Signing in…")
        } else {
            ui::t("Sign In")
        };

        v_flex()
            .gap_2()
            .when(!self.compact, |this| {
                this.child(Label::new(subscription_description()))
            })
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        Button::new("sign-in", button_label)
                            .when(!self.compact, |this| this.full_width())
                            .style(ButtonStyle::Outlined)
                            .size(ButtonSize::Medium)
                            .loading(is_signing_in)
                            .disabled(is_signing_in)
                            .on_click(move |_, _window, cx| {
                                provider_state.update(cx, |state, cx| state.sign_in(cx));
                            }),
                    )
                    .when(is_sign_in_cancellable, |this| {
                        this.child(
                            Button::new("cancel-sign-in", ui::t("Cancel"))
                                .style(ButtonStyle::Subtle)
                                .size(ButtonSize::Medium)
                                .on_click(move |_, _window, cx| {
                                    cancel_provider_state
                                        .update(cx, |state, cx| state.cancel_sign_in(cx));
                                }),
                        )
                    }),
            )
            .when_some(last_auth_error, |this, error| {
                this.child(
                    h_flex()
                        .gap_1()
                        .justify_center()
                        .child(
                            Icon::new(IconName::XCircle)
                                .color(Color::Error)
                                .size(IconSize::Small),
                        )
                        .child(Label::new(subscription_error_message(error)).color(Color::Error))
                        .when(error == SubscriptionError::DeleteCredentials, |this| {
                            this.child(
                                Button::new("retry-chatgpt-sign-out", ui::t("Retry Sign Out"))
                                    .size(ButtonSize::Default)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.state
                                            .update(cx, |state, cx| state.sign_out(cx))
                                            .detach_and_log_err(cx);
                                    })),
                            )
                        }),
                )
            })
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{AsyncApp, TestAppContext};
    use http_client::FakeHttpClient;
    use parking_lot::Mutex;
    use std::future::Future;
    use std::pin::Pin;

    #[gpui::test]
    async fn test_authenticate_awaits_initial_load(cx: &mut TestAppContext) {
        let creds_json = serde_json::json!({
            "access_token": "fresh_access",
            "refresh_token": "fresh_refresh",
            "expires_at_ms": u64::MAX,
            "account_id": null,
            "email": null,
        });
        let creds_provider = Arc::new(FakeCredentialsProvider::new());
        creds_provider.storage.lock().replace((
            "Bearer".to_string(),
            serde_json::to_vec(&creds_json).unwrap(),
        ));

        let http_client = FakeHttpClient::create(|_| async {
            Ok(http_client::Response::builder()
                .status(200)
                .body(http_client::AsyncBody::from(
                    serde_json::json!({
                        "models": [{
                            "slug": "gpt-account-default",
                            "display_name": "Account Default",
                            "default_reasoning_level": "medium",
                            "supported_reasoning_levels": [],
                            "visibility": "list",
                            "priority": 0,
                            "additional_speed_tiers": [],
                            "service_tiers": [],
                            "context_window": 128_000,
                            "max_context_window": null,
                            "input_modalities": ["text"]
                        }]
                    })
                    .to_string(),
                ))?)
        });

        let provider =
            cx.update(|cx| OpenAiSubscribedProvider::new(http_client, creds_provider, cx));

        // Before load completes, authenticate should still await the load.
        let auth_task = cx.update(|cx| provider.authenticate(cx));

        // Drive the load to completion.
        cx.run_until_parked();

        let result = auth_task.await;
        assert!(
            result.is_ok(),
            "authenticate should succeed after load completes with valid credentials"
        );
        cx.update(|cx| {
            let models = provider.provided_models(cx);
            assert_eq!(models.len(), 1);
            assert_eq!(
                models.first().map(|model| model.id().0.to_string()),
                Some("gpt-account-default".to_string())
            );
            assert_eq!(
                provider
                    .default_model(cx)
                    .map(|model| model.id().0.to_string()),
                Some("gpt-account-default".to_string())
            );
        });
    }

    struct FakeCredentialsProvider {
        storage: Mutex<Option<(String, Vec<u8>)>>,
    }

    impl FakeCredentialsProvider {
        fn new() -> Self {
            Self {
                storage: Mutex::new(None),
            }
        }
    }

    impl CredentialsProvider for FakeCredentialsProvider {
        fn read_credentials<'a>(
            &'a self,
            _url: &'a str,
            _cx: &'a AsyncApp,
        ) -> Pin<Box<dyn Future<Output = Result<Option<(String, Vec<u8>)>>> + 'a>> {
            Box::pin(async { Ok(self.storage.lock().clone()) })
        }

        fn write_credentials<'a>(
            &'a self,
            _url: &'a str,
            username: &'a str,
            password: &'a [u8],
            _cx: &'a AsyncApp,
        ) -> Pin<Box<dyn Future<Output = Result<()>> + 'a>> {
            self.storage
                .lock()
                .replace((username.to_string(), password.to_vec()));
            Box::pin(async { Ok(()) })
        }

        fn delete_credentials<'a>(
            &'a self,
            _url: &'a str,
            _cx: &'a AsyncApp,
        ) -> Pin<Box<dyn Future<Output = Result<()>> + 'a>> {
            *self.storage.lock() = None;
            Box::pin(async { Ok(()) })
        }
    }
}
