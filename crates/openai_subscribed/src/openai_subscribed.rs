use anyhow::{Context as _, Result, anyhow};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use credentials_provider::CredentialsProvider;
use futures::{FutureExt, StreamExt, TryStreamExt, future::BoxFuture, future::Shared};
use gpui::{AsyncApp, Context, Entity, SharedString, Task, TaskExt as _, WeakEntity};
use gpui_util::ResultExt as _;
use http_client::{
    AsyncBody, CustomHeaders, HttpClient, Method, Request as HttpRequest, RequestBuilderExt as _,
    StatusCode,
    http::{HeaderName, HeaderValue},
};
use language_model::{
    CompactionResult, LanguageModel, LanguageModelCompletionError, LanguageModelCompletionEvent,
    LanguageModelCompletionStream, LanguageModelEffortLevel, LanguageModelId, LanguageModelName,
    LanguageModelProviderId, LanguageModelProviderName, LanguageModelRequest,
    LanguageModelToolChoiceSupport, PromptCompactionStrategy, ProviderErrorCategory, RateLimiter,
    Speed,
};
use open_ai::{
    ReasoningEffort,
    responses::{ResponseInputItem, stream_response},
};
use rand::RngCore as _;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use url::form_urlencoded;

use open_ai::completion::{OpenAiResponseEventMapper, into_open_ai_response};

pub const PROVIDER_ID: LanguageModelProviderId = LanguageModelProviderId::new("openai-subscribed");
pub const PROVIDER_NAME: LanguageModelProviderName =
    LanguageModelProviderName::new("ChatGPT Subscription");

const CODEX_BASE_URL: &str = "https://chatgpt.com/backend-api/codex";
const OPENAI_TOKEN_URL: &str = "https://auth.openai.com/oauth/token";
const OPENAI_AUTHORIZE_URL: &str = "https://auth.openai.com/oauth/authorize";
const CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";

const CREDENTIALS_KEY: &str = "https://chatgpt.com/backend-api/codex";
const TOKEN_REFRESH_BUFFER_MS: u64 = Duration::from_mins(5).as_millis() as u64;
/// Client compatibility version sent to the ChatGPT model catalog.
///
/// The backend compares this value with each model's `minimal_client_version`.
const MODEL_CATALOG_CLIENT_VERSION: &str = "0.999.0";
/// How long credential loading and sign-in wait for model discovery before
/// continuing with the models known so far.
///
/// Model discovery is startup-critical, so this matches the 5s bound Codex uses.
const MODEL_CATALOG_WAIT_TIMEOUT: Duration = Duration::from_secs(5);
/// The authenticated catalog can take tens of seconds to respond, so the request
/// keeps running in the background well past [`MODEL_CATALOG_WAIT_TIMEOUT`].
const MODEL_CATALOG_REQUEST_TIMEOUT: Duration = Duration::from_secs(60);
const MODEL_CATALOG_INITIAL_RETRY_DELAY: Duration = Duration::from_secs(1);
const MODEL_CATALOG_MAX_RETRY_DELAY: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubscriptionError {
    Http(StatusCode),
    Connection,
    ResponseRead,
    TimedOut,
    InvalidResponse,
    NoVisibleModels,
    SignIn,
    SessionExpired,
    SessionChanged,
    NoCredentials,
    ReadCredentials,
    SaveCredentials,
    DeleteCredentials,
}

impl std::fmt::Display for SubscriptionError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Http(status) => write!(
                formatter,
                "ChatGPT subscription request failed (HTTP {status})"
            ),
            _ => write!(formatter, "ChatGPT subscription error: {self:?}"),
        }
    }
}

impl std::error::Error for SubscriptionError {}

type CredentialChange = Shared<Task<Result<(), SubscriptionError>>>;

#[derive(Serialize, Deserialize, Clone, Debug)]
struct CodexCredentials {
    access_token: String,
    refresh_token: String,
    expires_at_ms: u64,
    account_id: Option<String>,
    email: Option<String>,
}

impl CodexCredentials {
    fn is_expired(&self) -> bool {
        let now = now_ms();
        now + TOKEN_REFRESH_BUFFER_MS >= self.expires_at_ms
    }
}

enum SignInState {
    Idle,
    Authorizing(Task<Result<()>>),
    PersistingCredentials { _task: Task<Result<()>> },
}

pub struct State {
    credentials: Option<CodexCredentials>,
    sign_in_state: SignInState,
    refresh_task: Option<Shared<Task<Result<CodexCredentials, SubscriptionError>>>>,
    credential_change: Option<CredentialChange>,
    session_only: bool,
    load_task: Option<Shared<Task<Result<(), Arc<anyhow::Error>>>>>,
    credentials_provider: Arc<dyn CredentialsProvider>,
    http_client: Arc<dyn HttpClient>,
    client_version: SharedString,
    available_models: Vec<ChatGptModel>,
    auth_generation: u64,
    model_catalog_generation: u64,
    last_auth_error: Option<SubscriptionError>,
    last_model_catalog_error: Option<SubscriptionError>,
}

impl State {
    /// Creates state and starts loading persisted credentials.
    ///
    /// Model discovery requests the ungated account catalog because host
    /// application versions are unrelated to Codex CLI compatibility versions.
    ///
    /// [`State::load_task`] resolves once the load finishes.
    pub fn new(
        http_client: Arc<dyn HttpClient>,
        credentials_provider: Arc<dyn CredentialsProvider>,
        cx: &mut Context<Self>,
    ) -> Self {
        // Isolated development windows must never import or persist real test logins.
        let session_only = cfg!(debug_assertions)
            && std::env::var_os("LUMA_EPHEMERAL_CHATGPT").is_some_and(|value| value == "1");
        Self::with_storage(http_client, credentials_provider, session_only, cx)
    }

    fn with_storage(
        http_client: Arc<dyn HttpClient>,
        credentials_provider: Arc<dyn CredentialsProvider>,
        session_only: bool,
        cx: &mut Context<Self>,
    ) -> Self {
        let load_task = cx
            .spawn({
                let credentials_provider = credentials_provider.clone();
                async move |this, cx| {
                    if session_only {
                        this.update(cx, |state, cx| {
                            state.load_task = None;
                            cx.notify();
                        })?;
                        return Ok(());
                    }
                    let result = language_model::read_credentials(
                        credentials_provider.as_ref(),
                        CREDENTIALS_KEY,
                        cx,
                    )
                    .await;
                    let refresh_models_task = this.update(cx, |state, cx| {
                        if state.auth_generation != 0 {
                            return None;
                        }
                        match result {
                            Ok(Some((_, bytes))) => {
                                match serde_json::from_slice::<CodexCredentials>(&bytes) {
                                    Ok(credentials) => {
                                        state.auth_generation =
                                            state.auth_generation.wrapping_add(1);
                                        state.credentials = Some(credentials);
                                    }
                                    Err(_) => {
                                        state.last_auth_error =
                                            Some(SubscriptionError::ReadCredentials);
                                    }
                                }
                            }
                            Ok(None) => {}
                            Err(_) => {
                                state.last_auth_error = Some(SubscriptionError::ReadCredentials);
                            }
                        }
                        state
                            .is_authenticated()
                            .then(|| state.refresh_model_catalog(cx))
                    })?;
                    if let Some(refresh_models_task) = refresh_models_task {
                        wait_for_model_catalog(refresh_models_task, cx).await;
                    }
                    this.update(cx, |state, cx| {
                        state.load_task = None;
                        cx.notify();
                    })?;
                    Ok::<(), Arc<anyhow::Error>>(())
                }
            })
            .shared();

        Self {
            credentials: None,
            sign_in_state: SignInState::Idle,
            refresh_task: None,
            credential_change: None,
            session_only,
            load_task: Some(load_task),
            credentials_provider,
            http_client,
            client_version: MODEL_CATALOG_CLIENT_VERSION.into(),
            available_models: ChatGptModel::all(),
            auth_generation: 0,
            model_catalog_generation: 0,
            last_auth_error: None,
            last_model_catalog_error: None,
        }
    }

    pub fn quota_generation(&self) -> u64 {
        self.auth_generation
    }

    pub fn is_authenticated(&self) -> bool {
        self.credentials.is_some()
    }

    pub fn email(&self) -> Option<&str> {
        self.credentials.as_ref().and_then(|c| c.email.as_deref())
    }

    pub fn is_signing_in(&self) -> bool {
        !matches!(self.sign_in_state, SignInState::Idle)
    }

    pub fn is_sign_in_cancellable(&self) -> bool {
        matches!(self.sign_in_state, SignInState::Authorizing(_))
    }

    fn begin_persisting_credentials(&mut self, cx: &mut Context<Self>) {
        let sign_in_state = std::mem::replace(&mut self.sign_in_state, SignInState::Idle);
        self.sign_in_state = match sign_in_state {
            SignInState::Authorizing(task) => {
                cx.notify();
                SignInState::PersistingCredentials { _task: task }
            }
            sign_in_state => sign_in_state,
        };
    }

    pub fn last_auth_error(&self) -> Option<SubscriptionError> {
        self.last_auth_error
    }

    pub fn model_catalog_error(&self) -> Option<SubscriptionError> {
        self.last_model_catalog_error
    }

    pub fn uses_account_models(&self) -> bool {
        matches!(
            self.available_models.first(),
            Some(ChatGptModel::Discovered(_))
        )
    }

    pub fn retry_model_catalog(&mut self, cx: &mut Context<Self>) {
        if self.is_authenticated() && self.last_model_catalog_error.take().is_some() {
            let refresh = self.refresh_model_catalog(cx);
            cx.spawn(async move |_, _| log_model_catalog_error(refresh.await))
                .detach();
            cx.notify();
        }
    }

    pub fn available_models(&self) -> &[ChatGptModel] {
        &self.available_models
    }

    pub fn default_model(&self) -> Option<ChatGptModel> {
        self.available_models.first().cloned()
    }

    pub fn default_fast_model(&self) -> Option<ChatGptModel> {
        self.available_models
            .iter()
            .find(|model| model.id() == "gpt-5.6-luna")
            .cloned()
    }

    /// The in-flight task loading persisted credentials, or `None` once the
    /// initial load has finished.
    pub fn load_task(&self) -> Option<Shared<Task<Result<(), Arc<anyhow::Error>>>>> {
        self.load_task.clone()
    }

    fn refresh_model_catalog(
        &mut self,
        cx: &mut Context<Self>,
    ) -> Task<Result<(), Arc<anyhow::Error>>> {
        self.model_catalog_generation = self.model_catalog_generation.wrapping_add(1);
        let model_catalog_generation = self.model_catalog_generation;
        let http_client = self.http_client.clone();
        let client_version = self.client_version.clone();

        cx.spawn(async move |this, cx| {
            let mut retry_delay = MODEL_CATALOG_INITIAL_RETRY_DELAY;
            while this
                .read_with(&*cx, |state, _| {
                    state.model_catalog_generation == model_catalog_generation
                })
                .map_err(Arc::new)?
            {
                let result = async {
                    let credentials = get_fresh_credentials(&this, &http_client, cx).await?;
                    let request =
                        list_models(http_client.as_ref(), &credentials, client_version.as_ref());
                    let timeout = cx
                        .background_executor()
                        .timer(MODEL_CATALOG_REQUEST_TIMEOUT);
                    futures::select! {
                        result = request.fuse() => result,
                        () = timeout.fuse() => Err(SubscriptionError::TimedOut),
                    }
                }
                .await;

                let error = match result {
                    Ok(models) => {
                        return this
                            .update(cx, |state, cx| {
                                if state.model_catalog_generation == model_catalog_generation {
                                    state.available_models = models;
                                    state.last_model_catalog_error = None;
                                    cx.notify();
                                }
                            })
                            .map_err(Arc::new);
                    }
                    Err(error) => error,
                };

                this.update(cx, |state, cx| {
                    if state.model_catalog_generation == model_catalog_generation
                        && state.last_model_catalog_error != Some(error)
                    {
                        state.last_model_catalog_error = Some(error);
                        cx.notify();
                    }
                })
                .map_err(Arc::new)?;

                if !matches!(
                    error,
                    SubscriptionError::Connection
                        | SubscriptionError::ResponseRead
                        | SubscriptionError::TimedOut
                ) {
                    return Err(Arc::new(error.into()));
                }

                cx.background_executor().timer(retry_delay).await;
                retry_delay = (retry_delay * 2).min(MODEL_CATALOG_MAX_RETRY_DELAY);
            }

            Ok(())
        })
    }

    fn reset_model_catalog(&mut self) {
        self.model_catalog_generation = self.model_catalog_generation.wrapping_add(1);
        self.available_models = ChatGptModel::all();
        self.last_model_catalog_error = None;
    }

    // Enqueue while holding the state update so the keychain observes the same
    // order as sign-in, refresh and sign-out, even if a waiter is cancelled.
    fn change_credentials(
        &mut self,
        credentials: Option<CodexCredentials>,
        cx: &mut Context<Self>,
    ) -> CredentialChange {
        if self.session_only {
            return Task::ready(Ok(())).shared();
        }
        let previous = self.credential_change.take();
        let provider = self.credentials_provider.clone();
        let generation = self.auth_generation;
        let change = cx
            .spawn(async move |this, cx| {
                if let Some(previous) = previous
                    && let Err(error) = previous.await
                {
                    log::warn!("Previous ChatGPT credential change failed: {error}");
                }
                if let Some(credentials) = credentials {
                    let bytes = serde_json::to_vec(&credentials)
                        .map_err(|_| SubscriptionError::SaveCredentials)?;
                    provider
                        .write_credentials(CREDENTIALS_KEY, "Bearer", &bytes, cx)
                        .await
                        .map_err(|_| SubscriptionError::SaveCredentials)
                } else if provider
                    .delete_credentials(CREDENTIALS_KEY, cx)
                    .await
                    .is_err()
                {
                    this.update(cx, |state, cx| {
                        if state.auth_generation == generation {
                            state.last_auth_error = Some(SubscriptionError::DeleteCredentials);
                            cx.notify();
                        }
                    })
                    .log_err();
                    Err(SubscriptionError::DeleteCredentials)
                } else {
                    Ok(())
                }
            })
            .shared();
        self.credential_change = Some(change.clone());
        change
    }

    /// Starts the browser-based OAuth sign-in flow. No-op while a sign-in is
    /// already in progress; observe the entity to react to the outcome.
    pub fn sign_in(&mut self, cx: &mut Context<Self>) {
        if self.is_signing_in() || self.is_authenticated() {
            return;
        }

        self.auth_generation = self.auth_generation.wrapping_add(1);
        let generation = self.auth_generation;
        let http_client = self.http_client.clone();
        let task = cx.spawn(async move |this, cx| {
            let result = match do_oauth_flow(http_client, cx).await {
                Ok(credentials) => {
                    let change = this.update(cx, |state, cx| {
                        if state.auth_generation != generation {
                            return None;
                        }
                        state.begin_persisting_credentials(cx);
                        Some(state.change_credentials(Some(credentials.clone()), cx))
                    })?;
                    let Some(change) = change else {
                        return Ok(());
                    };
                    change.await.map(|()| credentials)
                }
                Err(error) => Err(error
                    .downcast::<SubscriptionError>()
                    .unwrap_or(SubscriptionError::SignIn)),
            };
            let refresh = this.update(cx, |state, cx| {
                if state.auth_generation != generation {
                    return None;
                }
                match result {
                    Ok(credentials) => {
                        state.credentials = Some(credentials);
                        state.last_auth_error = None;
                        cx.notify();
                        Some(state.refresh_model_catalog(cx))
                    }
                    Err(error) => {
                        log::warn!("ChatGPT sign-in failed: {error}");
                        state.last_auth_error = Some(error);
                        state.sign_in_state = SignInState::Idle;
                        cx.notify();
                        None
                    }
                }
            })?;
            if let Some(refresh) = refresh {
                wait_for_model_catalog(refresh, cx).await;
                this.update(cx, |state, cx| {
                    if state.auth_generation == generation {
                        state.sign_in_state = SignInState::Idle;
                        cx.notify();
                    }
                })?;
            }
            Ok(())
        });

        self.last_auth_error = None;
        self.sign_in_state = SignInState::Authorizing(task);
        cx.notify();
    }

    pub fn cancel_sign_in(&mut self, cx: &mut Context<Self>) {
        if matches!(self.sign_in_state, SignInState::Authorizing(_)) {
            self.sign_in_state = SignInState::Idle;
            cx.notify();
        }
    }

    /// Clears credentials and in-flight work immediately (so observers see the
    /// sign-out right away); the returned task deletes the persisted
    /// credentials.
    pub fn sign_out(&mut self, cx: &mut Context<Self>) -> Task<Result<()>> {
        self.auth_generation = self.auth_generation.wrapping_add(1);
        self.credentials = None;
        self.sign_in_state = SignInState::Idle;
        self.refresh_task = None;
        self.last_auth_error = None;
        self.reset_model_catalog();
        cx.notify();

        let change = self.change_credentials(None, cx);
        cx.spawn(async move |_, _| Ok(change.await?))
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum ChatGptModel {
    Gpt56Sol,
    Gpt56Terra,
    Gpt56Luna,
    Gpt55,
    Gpt54,
    Gpt54Mini,
    Discovered(Box<DiscoveredChatGptModel>),
}

#[derive(Clone, Debug, PartialEq)]
pub struct DiscoveredChatGptModel {
    id: String,
    display_name: String,
    max_token_count: u64,
    supports_images: bool,
    default_reasoning_effort: Option<ReasoningEffort>,
    supported_reasoning_efforts: Vec<ReasoningEffort>,
    supports_priority: bool,
    supports_ultrafast: bool,
}

impl ChatGptModel {
    pub fn all() -> Vec<Self> {
        vec![
            Self::Gpt56Sol,
            Self::Gpt56Terra,
            Self::Gpt56Luna,
            Self::Gpt55,
            Self::Gpt54,
            Self::Gpt54Mini,
        ]
    }

    pub fn id(&self) -> &str {
        match self {
            Self::Gpt56Sol => "gpt-5.6-sol",
            Self::Gpt56Terra => "gpt-5.6-terra",
            Self::Gpt56Luna => "gpt-5.6-luna",
            Self::Gpt55 => "gpt-5.5",
            Self::Gpt54 => "gpt-5.4",
            Self::Gpt54Mini => "gpt-5.4-mini",
            Self::Discovered(model) => &model.id,
        }
    }

    pub fn display_name(&self) -> &str {
        match self {
            Self::Gpt56Sol => "GPT-5.6 Sol",
            Self::Gpt56Terra => "GPT-5.6 Terra",
            Self::Gpt56Luna => "GPT-5.6 Luna",
            Self::Gpt55 => "GPT-5.5",
            Self::Gpt54 => "GPT-5.4",
            Self::Gpt54Mini => "GPT-5.4 Mini",
            Self::Discovered(model) => &model.display_name,
        }
    }

    fn max_token_count(&self) -> u64 {
        match self {
            Self::Gpt56Sol | Self::Gpt56Terra | Self::Gpt56Luna => 372_000,
            Self::Gpt55 | Self::Gpt54 | Self::Gpt54Mini => 272_000,
            Self::Discovered(model) => model.max_token_count,
        }
    }

    fn max_output_tokens(&self) -> Option<u64> {
        // Codex model metadata does not expose a max output token cap for these
        // models. Source: openai/codex models-manager/models.json.
        None
    }

    fn supports_images(&self) -> bool {
        match self {
            Self::Discovered(model) => model.supports_images,
            _ => true,
        }
    }

    fn default_reasoning_effort(&self) -> Option<ReasoningEffort> {
        match self {
            Self::Gpt56Sol => Some(ReasoningEffort::Low),
            Self::Gpt56Terra | Self::Gpt56Luna | Self::Gpt55 | Self::Gpt54 | Self::Gpt54Mini => {
                Some(ReasoningEffort::Medium)
            }
            Self::Discovered(model) => model.default_reasoning_effort,
        }
    }

    fn supported_reasoning_efforts(&self) -> &[ReasoningEffort] {
        match self {
            Self::Gpt56Sol | Self::Gpt56Terra | Self::Gpt56Luna => &[
                ReasoningEffort::Low,
                ReasoningEffort::Medium,
                ReasoningEffort::High,
                ReasoningEffort::XHigh,
                ReasoningEffort::Max,
            ],
            Self::Gpt55 | Self::Gpt54 | Self::Gpt54Mini => &[
                ReasoningEffort::Low,
                ReasoningEffort::Medium,
                ReasoningEffort::High,
                ReasoningEffort::XHigh,
            ],
            Self::Discovered(model) => &model.supported_reasoning_efforts,
        }
    }

    fn supports_parallel_tool_calls(&self) -> bool {
        true
    }

    fn supports_prompt_cache_key(&self) -> bool {
        true
    }

    pub fn supports_priority(&self) -> bool {
        match self {
            Self::Gpt56Sol | Self::Gpt56Terra | Self::Gpt56Luna | Self::Gpt55 | Self::Gpt54 => true,
            Self::Gpt54Mini => false,
            Self::Discovered(model) => model.supports_priority,
        }
    }

    pub fn supports_ultrafast(&self) -> bool {
        matches!(self, Self::Discovered(model) if model.supports_ultrafast)
    }
}

fn codex_responses_request(
    model: &ChatGptModel,
    mut request: LanguageModelRequest,
) -> Result<open_ai::responses::Request> {
    request.speed = request.speed.filter(|speed| match speed {
        Speed::Standard => true,
        Speed::Fast => model.supports_priority(),
        Speed::Ultrafast => model.supports_ultrafast(),
    });
    into_open_ai_response(
        request,
        model.id(),
        model.supports_parallel_tool_calls(),
        model.supports_prompt_cache_key(),
        None,
        model.default_reasoning_effort(),
        model
            .supported_reasoning_efforts()
            .contains(&ReasoningEffort::None),
        &PROVIDER_ID,
    )
}

fn codex_extra_headers(
    credentials: &CodexCredentials,
    routing_cache_key: Option<&str>,
) -> CustomHeaders {
    let mut header_pairs: Vec<(HeaderName, HeaderValue)> = vec![
        (
            HeaderName::from_static("originator"),
            HeaderValue::from_static("zed"),
        ),
        (
            HeaderName::from_static("openai-beta"),
            HeaderValue::from_static("responses=experimental"),
        ),
    ];
    if let Some(id) = &credentials.account_id
        && !id.is_empty()
        && let Ok(value) = HeaderValue::from_str(id)
    {
        header_pairs.push((HeaderName::from_static("chatgpt-account-id"), value));
    }
    if let Some(routing_cache_key) = routing_cache_key
        && let Ok(value) = HeaderValue::from_str(routing_cache_key)
    {
        header_pairs.push((HeaderName::from_static("session-id"), value.clone()));
        header_pairs.push((HeaderName::from_static("thread-id"), value));
    }
    CustomHeaders::new(header_pairs)
}

/// The subscription is managed by Luma, independently of any Codex CLI login.
pub fn account_quota(
    state: &Entity<State>,
    cx: &mut gpui::App,
) -> Task<Result<language_model::AccountQuota, SubscriptionError>> {
    let generation = state.read(cx).auth_generation;
    let state = state.downgrade();
    cx.spawn(async move |cx| {
        let timeout = cx.background_executor().timer(Duration::from_secs(8));
        let request = async {
            let client = state
                .read_with(&*cx, |state, _| {
                    (state.auth_generation == generation).then(|| state.http_client.clone())
                })
                .ok()
                .flatten()
                .ok_or(SubscriptionError::SessionChanged)?;
            let credentials = get_fresh_credentials(&state, &client, cx).await?;
            let result = fetch_quota(client.as_ref(), &credentials).await;
            if state.read_with(&*cx, |state, _| state.auth_generation).ok() != Some(generation) {
                return Err(SubscriptionError::SessionChanged);
            }
            result
        };
        futures::select_biased! {
            result = request.fuse() => result,
            _ = timeout.fuse() => Err(SubscriptionError::TimedOut),
        }
    })
}

async fn fetch_quota(
    client: &dyn HttpClient,
    credentials: &CodexCredentials,
) -> Result<language_model::AccountQuota, SubscriptionError> {
    use smol::io::AsyncReadExt as _;
    const MAX_BODY: u64 = 128 * 1024;
    let mut builder = HttpRequest::builder()
        .method(Method::GET)
        .uri("https://chatgpt.com/backend-api/wham/usage")
        .header("Accept", "application/json")
        .header("Cache-Control", "no-store")
        .header(
            "Authorization",
            format!("Bearer {}", credentials.access_token),
        );
    if let Some(id) = credentials
        .account_id
        .as_deref()
        .filter(|id| !id.is_empty())
    {
        builder = builder.header("ChatGPT-Account-Id", id);
    }
    let request = builder
        .body(AsyncBody::default())
        .map_err(|_| SubscriptionError::SessionExpired)?;
    let response = client
        .send(request)
        .await
        .map_err(|_| SubscriptionError::Connection)?;
    if !response.status().is_success() {
        return Err(SubscriptionError::Http(response.status()));
    }
    let mut body = Vec::new();
    response
        .into_body()
        .take(MAX_BODY + 1)
        .read_to_end(&mut body)
        .await
        .map_err(|_| SubscriptionError::ResponseRead)?;
    if body.len() as u64 > MAX_BODY {
        return Err(SubscriptionError::InvalidResponse);
    }
    parse_quota(&body, credentials.account_id.as_deref())
}

fn parse_quota(
    body: &[u8],
    account: Option<&str>,
) -> Result<language_model::AccountQuota, SubscriptionError> {
    let payload: serde_json::Value =
        serde_json::from_slice(body).map_err(|_| SubscriptionError::InvalidResponse)?;
    if !payload.is_object() {
        return Err(SubscriptionError::InvalidResponse);
    }
    if let (Some(expected), Some(actual)) = (account, payload["account_id"].as_str())
        && !expected.is_empty()
        && expected != actual
    {
        return Err(SubscriptionError::SessionChanged);
    }
    let label = |value: &serde_json::Value| {
        value
            .as_str()
            .map(str::trim)
            .filter(|value| {
                !value.is_empty()
                    && value.len() <= 64
                    && value
                        .chars()
                        .all(|ch| ch.is_alphanumeric() || " _.-+".contains(ch))
            })
            .map(str::to_owned)
    };
    let credits = &payload["credits"]["balance"];
    let mut quota = language_model::AccountQuota {
        plan: label(&payload["plan_type"]),
        exhausted: payload["rate_limit"]["limit_reached"] == true
            || payload["rate_limit"]["allowed"] == false,
        credits: credits
            .as_f64()
            .or_else(|| credits.as_str()?.parse().ok())
            .filter(|balance| balance.is_finite()),
        unlimited_credits: payload["credits"]["unlimited"] == true,
        ..Default::default()
    };
    let mut push_windows = |limit: &serde_json::Value, name: Option<String>| {
        for key in ["primary_window", "secondary_window"] {
            let window = &limit[key];
            let Some(used_percent) = window["used_percent"]
                .as_f64()
                .filter(|used| (0.0..=100.0).contains(used))
            else {
                continue;
            };
            quota.windows.push(language_model::QuotaWindow {
                name: name.clone(),
                used_percent,
                duration_seconds: window["limit_window_seconds"]
                    .as_u64()
                    .filter(|seconds| *seconds > 0),
                resets_at: window["reset_at"]
                    .as_i64()
                    .filter(|timestamp| *timestamp > 0),
            });
        }
    };
    push_windows(&payload["rate_limit"], None);
    if let Some(items) = payload["additional_rate_limits"].as_array() {
        for item in items.iter().take(5) {
            if let Some(name) =
                label(&item["limit_name"]).or_else(|| label(&item["metered_feature"]))
            {
                push_windows(&item["rate_limit"], Some(name));
            }
        }
    }
    Ok(quota)
}

#[derive(Deserialize)]
struct ModelsResponse {
    models: Vec<CatalogModel>,
}

#[derive(Deserialize)]
struct CatalogModel {
    slug: String,
    display_name: String,
    default_reasoning_level: Option<String>,
    #[serde(default)]
    supported_reasoning_levels: Vec<ReasoningEffortPreset>,
    visibility: ModelVisibility,
    priority: i32,
    #[serde(default)]
    additional_speed_tiers: Vec<String>,
    #[serde(default)]
    service_tiers: Vec<ModelServiceTier>,
    context_window: Option<u64>,
    max_context_window: Option<u64>,
    input_modalities: Option<Vec<String>>,
}

#[derive(Deserialize)]
struct ReasoningEffortPreset {
    effort: String,
}

#[derive(Deserialize)]
struct ModelServiceTier {
    id: String,
}

#[derive(Clone, Copy, Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
enum ModelVisibility {
    List,
    Hide,
    None,
}

impl From<CatalogModel> for ChatGptModel {
    fn from(model: CatalogModel) -> Self {
        let default_reasoning_effort = model
            .default_reasoning_level
            .as_deref()
            .and_then(parse_reasoning_effort);
        let mut supported_reasoning_efforts = model
            .supported_reasoning_levels
            .iter()
            .filter_map(|preset| parse_reasoning_effort(&preset.effort))
            .collect::<Vec<_>>();
        if supported_reasoning_efforts.is_empty()
            && let Some(default_reasoning_effort) = default_reasoning_effort
        {
            supported_reasoning_efforts.push(default_reasoning_effort);
        }
        let supports_priority = model
            .additional_speed_tiers
            .iter()
            .any(|tier| tier == "fast")
            || model
                .service_tiers
                .iter()
                .any(|tier| matches!(tier.id.as_str(), "priority" | "fast"));
        let supports_ultrafast = model
            .service_tiers
            .iter()
            .any(|tier| tier.id == "ultrafast");
        let supports_images = model
            .input_modalities
            .as_ref()
            .is_none_or(|modalities| modalities.iter().any(|modality| modality == "image"));

        Self::Discovered(Box::new(DiscoveredChatGptModel {
            id: model.slug,
            display_name: model.display_name,
            max_token_count: model
                .context_window
                .or(model.max_context_window)
                .unwrap_or(272_000),
            supports_images,
            default_reasoning_effort,
            supported_reasoning_efforts,
            supports_priority,
            supports_ultrafast,
        }))
    }
}

fn parse_reasoning_effort(effort: &str) -> Option<ReasoningEffort> {
    match effort {
        "none" => Some(ReasoningEffort::None),
        "minimal" => Some(ReasoningEffort::Minimal),
        "low" => Some(ReasoningEffort::Low),
        "medium" => Some(ReasoningEffort::Medium),
        "high" => Some(ReasoningEffort::High),
        "xhigh" => Some(ReasoningEffort::XHigh),
        "max" => Some(ReasoningEffort::Max),
        _ => None,
    }
}

async fn list_models(
    http_client: &dyn HttpClient,
    credentials: &CodexCredentials,
    client_version: &str,
) -> Result<Vec<ChatGptModel>, SubscriptionError> {
    let query = form_urlencoded::Serializer::new(String::new())
        .append_pair("client_version", client_version)
        .finish();
    let uri = format!("{CODEX_BASE_URL}/models?{query}");
    let extra_headers = codex_extra_headers(credentials, None);
    let request = HttpRequest::builder()
        .method(Method::GET)
        .uri(uri)
        .header("Accept", "application/json")
        .header(
            "Authorization",
            format!("Bearer {}", credentials.access_token),
        )
        .extra_headers(&extra_headers)
        .body(AsyncBody::default())
        .map_err(|_| SubscriptionError::SessionExpired)?;
    let mut response = http_client
        .send(request)
        .await
        .map_err(|_| SubscriptionError::Connection)?;
    if !response.status().is_success() {
        return Err(SubscriptionError::Http(response.status()));
    }
    let mut body = Vec::new();
    smol::io::AsyncReadExt::read_to_end(response.body_mut(), &mut body)
        .await
        .map_err(|_| SubscriptionError::ResponseRead)?;
    let mut models = serde_json::from_slice::<ModelsResponse>(&body)
        .map_err(|_| SubscriptionError::InvalidResponse)?
        .models;
    models.retain(|model| model.visibility == ModelVisibility::List);
    models.sort_by_key(|model| model.priority);
    if models.is_empty() {
        return Err(SubscriptionError::NoVisibleModels);
    }
    Ok(models.into_iter().map(ChatGptModel::from).collect())
}

/// Describes a ChatGPT subscription model as a [`LanguageModel`].
pub fn language_model(model: &ChatGptModel) -> LanguageModel {
    let default_effort = model.default_reasoning_effort();
    let supported_effort_levels = model
        .supported_reasoning_efforts()
        .iter()
        .copied()
        .filter_map(|effort| {
            let (name, value) = match effort {
                ReasoningEffort::None => return None,
                ReasoningEffort::Minimal => ("Minimal", "minimal"),
                ReasoningEffort::Low => ("Low", "low"),
                ReasoningEffort::Medium => ("Medium", "medium"),
                ReasoningEffort::High => ("High", "high"),
                ReasoningEffort::XHigh => ("Extra High", "xhigh"),
                ReasoningEffort::Max => ("Max", "max"),
            };

            Some(LanguageModelEffortLevel {
                name: name.into(),
                value: value.into(),
                is_default: Some(effort) == default_effort,
                supports_disabling_thinking: None,
            })
        })
        .collect();
    LanguageModel {
        supports_tools: true,
        supports_images: model.supports_images(),
        tool_choice_support: LanguageModelToolChoiceSupport::ALL,
        prompt_compaction_strategy: PromptCompactionStrategy::PreserveRequestPrefix,
        supports_streaming_tools: true,
        supports_thinking: true,
        supports_fast_mode: model.supports_priority(),
        supports_ultrafast_mode: model.supports_ultrafast(),
        supports_server_side_compaction: true,
        supports_explicit_compaction: true,
        supported_effort_levels,
        max_output_tokens: model.max_output_tokens(),
        ..LanguageModel::new(
            LanguageModelId::from(model.id().to_string()),
            LanguageModelName::from(model.display_name().to_string()),
            PROVIDER_ID,
            PROVIDER_NAME,
            format!("openai-subscribed/{}", model.id()),
            model.max_token_count(),
        )
    }
}

/// Compacts `request`'s conversation with the ChatGPT model `model`, using
/// `state`'s credentials, which are refreshed as needed.
pub fn compact(
    model: &ChatGptModel,
    state: &Entity<State>,
    request_limiter: &RateLimiter,
    request: LanguageModelRequest,
    cx: &AsyncApp,
) -> BoxFuture<'static, Result<CompactionResult, LanguageModelCompletionError>> {
    let mut responses_request = match codex_responses_request(model, request) {
        Ok(responses_request) => responses_request,
        Err(error) => return async move { Err(error.into()) }.boxed(),
    };
    responses_request.context_management = None;
    responses_request
        .input
        .push(ResponseInputItem::CompactionTrigger);

    let stream = stream_subscription_response(state, request_limiter, responses_request, cx);
    async move {
        let mut event_stream = stream.await?;
        let mut compacted_context = None;
        let mut usage = language_model::TokenUsage::default();

        while let Some(event) = event_stream.next().await {
            match event? {
                LanguageModelCompletionEvent::Compaction(
                    language_model::CompactionUpdate::Finished(context),
                ) => {
                    if compacted_context.replace(context).is_some() {
                        return Err(LanguageModelCompletionError::Other(anyhow!(
                            "ChatGPT subscription compaction returned multiple replacement contexts"
                        )));
                    }
                }
                LanguageModelCompletionEvent::UsageUpdate(updated_usage) => {
                    usage = updated_usage;
                }
                _ => {}
            }
        }

        let context = compacted_context.ok_or_else(|| {
            LanguageModelCompletionError::Other(anyhow!(
                "ChatGPT subscription compaction returned no replacement context"
            ))
        })?;
        Ok(CompactionResult { context, usage })
    }
    .boxed()
}

/// Streams a completion of `request` from the ChatGPT model `model`, using
/// `state`'s credentials, which are refreshed as needed.
pub fn stream_completion(
    model: &ChatGptModel,
    state: &Entity<State>,
    request_limiter: &RateLimiter,
    request: LanguageModelRequest,
    cx: &AsyncApp,
) -> BoxFuture<'static, Result<LanguageModelCompletionStream, LanguageModelCompletionError>> {
    let responses_request = match codex_responses_request(model, request) {
        Ok(responses_request) => responses_request,
        Err(error) => return async move { Err(error.into()) }.boxed(),
    };

    stream_subscription_response(state, request_limiter, responses_request, cx)
}

fn stream_subscription_response(
    state: &Entity<State>,
    request_limiter: &RateLimiter,
    request: open_ai::responses::Request,
    cx: &AsyncApp,
) -> BoxFuture<'static, Result<LanguageModelCompletionStream, LanguageModelCompletionError>> {
    let generation = state.read_with(cx, |state, _| state.auth_generation);
    let state = state.downgrade();
    let request_limiter = request_limiter.clone();
    cx.spawn(async move |cx| {
        let executor = cx.background_executor().clone();
        let mut cx = cx.clone();
        let stream = request_limiter
            .stream(async move {
                // A request may have been queued before the user switched accounts.
                let http_client = state
                    .read_with(&cx, |state, _| {
                        (state.auth_generation == generation).then(|| state.http_client.clone())
                    })?
                    .ok_or(SubscriptionError::SessionChanged)?;
                let credentials = get_fresh_credentials(&state, &http_client, &mut cx).await?;
                let extra_headers =
                    codex_extra_headers(&credentials, request.prompt_cache_key.as_deref());
                stream_response(
                    http_client.as_ref(),
                    PROVIDER_NAME.0.as_str(),
                    CODEX_BASE_URL,
                    &credentials.access_token,
                    request,
                    &extra_headers,
                )
                .await
                .map_err(|error| subscription_completion_error(error.into()))
            })
            .await?;
        let mapper = OpenAiResponseEventMapper::new(PROVIDER_ID);
        Ok(language_model::stream_in_background(
            mapper
                .map_stream(stream.boxed())
                .map_err(subscription_completion_error)
                .boxed(),
            executor,
        ))
    })
    .boxed()
}

fn subscription_completion_error(
    error: LanguageModelCompletionError,
) -> LanguageModelCompletionError {
    match error {
        LanguageModelCompletionError::ProviderRejection {
            status,
            code,
            category,
            retry_after,
            ..
        } => {
            let category = match (status, code.as_deref()) {
                (Some(StatusCode::UNAUTHORIZED), _)
                | (_, Some("token_expired" | "invalid_token")) => {
                    ProviderErrorCategory::Authentication
                }
                _ => category,
            };
            let message = match category {
                ProviderErrorCategory::Authentication => "Sign in to ChatGPT again.",
                ProviderErrorCategory::Permission => {
                    "Your ChatGPT account does not have access to this model."
                }
                ProviderErrorCategory::PaymentRequired
                    if matches!(
                        code.as_deref(),
                        Some("usage_limit_reached" | "insufficient_quota")
                    ) =>
                {
                    "ChatGPT usage limit reached. Try again after your allowance resets."
                }
                ProviderErrorCategory::PaymentRequired => {
                    "ChatGPT denied access. Check your subscription."
                }
                ProviderErrorCategory::RateLimit => "Too many ChatGPT requests. Try again later.",
                ProviderErrorCategory::ContentPolicy => {
                    "ChatGPT declined this request under its content policy."
                }
                ProviderErrorCategory::Overloaded
                | ProviderErrorCategory::InternalServer
                | ProviderErrorCategory::Timeout => {
                    "ChatGPT is temporarily unavailable. Try again later."
                }
                _ => "ChatGPT could not complete this request.",
            };
            LanguageModelCompletionError::from_provider_response(
                PROVIDER_NAME,
                status,
                None,
                message.to_owned(),
                retry_after,
                category,
            )
        }
        LanguageModelCompletionError::HttpSend { host, .. } => {
            LanguageModelCompletionError::HttpSend {
                provider: PROVIDER_NAME,
                host,
                error: SubscriptionError::Connection.into(),
            }
        }
        LanguageModelCompletionError::ApiReadResponseError { error, .. } => {
            LanguageModelCompletionError::ApiReadResponseError {
                provider: PROVIDER_NAME,
                error: std::io::Error::from(error.kind()),
            }
        }
        _ => LanguageModelCompletionError::Other(SubscriptionError::InvalidResponse.into()),
    }
}

impl From<SubscriptionError> for LanguageModelCompletionError {
    fn from(error: SubscriptionError) -> Self {
        match error {
            SubscriptionError::NoCredentials => Self::NoApiKey {
                provider: PROVIDER_NAME,
            },
            SubscriptionError::SessionExpired => Self::from_provider_response(
                PROVIDER_NAME,
                None,
                None,
                "Sign in to ChatGPT again.".to_owned(),
                None,
                ProviderErrorCategory::Authentication,
            ),
            SubscriptionError::Http(status) => subscription_completion_error(
                Self::from_http_status(PROVIDER_NAME, status, String::new(), None),
            ),
            _ => Self::Other(error.into()),
        }
    }
}

async fn get_fresh_credentials(
    state: &WeakEntity<State>,
    http_client: &Arc<dyn HttpClient>,
    cx: &mut AsyncApp,
) -> Result<CodexCredentials, SubscriptionError> {
    let (credentials, existing_task, generation) = state
        .read_with(&*cx, |state, _| {
            (
                state.credentials.clone(),
                state.refresh_task.clone(),
                state.auth_generation,
            )
        })
        .map_err(|_| SubscriptionError::SessionChanged)?;
    let credentials = credentials.ok_or(SubscriptionError::NoCredentials)?;
    if !credentials.is_expired() {
        return Ok(credentials);
    }

    let shared_task = if let Some(task) = existing_task {
        task
    } else {
        let http_client = http_client.clone();
        state
            .update(cx, |state, cx| {
                let task = cx
                    .spawn(async move |this, cx| {
                        let result = refresh_token(&http_client, &credentials.refresh_token).await;
                        let change = this
                            .update(cx, |state, cx| {
                                if state.auth_generation != generation {
                                    return Err(SubscriptionError::SessionChanged);
                                }
                                match &result {
                                    Ok(refreshed) => {
                                        Ok(state.change_credentials(Some(refreshed.clone()), cx))
                                    }
                                    Err(error) => {
                                        state.refresh_task = None;
                                        if matches!(
                                            error,
                                            SubscriptionError::Http(
                                                StatusCode::BAD_REQUEST
                                                    | StatusCode::UNAUTHORIZED
                                                    | StatusCode::FORBIDDEN
                                            )
                                        ) {
                                            state.sign_out(cx).detach_and_log_err(cx);
                                            state.last_auth_error =
                                                Some(SubscriptionError::SessionExpired);
                                            return Err(SubscriptionError::SessionExpired);
                                        }
                                        Err(*error)
                                    }
                                }
                            })
                            .map_err(|_| SubscriptionError::SessionChanged)??;
                        let persisted = change.await;
                        this.update(cx, |state, cx| {
                            if state.auth_generation != generation {
                                return Err(SubscriptionError::SessionChanged);
                            }
                            state.refresh_task = None;
                            persisted?;
                            let refreshed = result?;
                            state.credentials = Some(refreshed.clone());
                            cx.notify();
                            Ok(refreshed)
                        })
                        .map_err(|_| SubscriptionError::SessionChanged)?
                    })
                    .shared();
                state.refresh_task = Some(task.clone());
                task
            })
            .map_err(|_| SubscriptionError::SessionChanged)?
    };

    let refreshed = shared_task.await?;
    // A waiter can resume after another task has already switched accounts.
    if state.read_with(&*cx, |state, _| state.auth_generation).ok() != Some(generation) {
        return Err(SubscriptionError::SessionChanged);
    }
    Ok(refreshed)
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: String,
    refresh_token: String,
    #[serde(default)]
    id_token: Option<String>,
    expires_in: u64,
    #[serde(default)]
    email: Option<String>,
}

// The OAuth client registered for `CLIENT_ID` (the Codex CLI's client) only allows
// `http://localhost:1455/auth/callback` and `http://localhost:1457/auth/callback`
// as redirect URIs; using anything else (different host, port, or path) causes
// auth.openai.com to reject the authorize request with a generic `unknown_error`
// before redirecting back. Keep these in sync with the Codex CLI's redirect URI
// allow-list (see codex-rs/login/src/server.rs in openai/codex).
const CODEX_CALLBACK_HOST: &str = "localhost";
const CODEX_CALLBACK_PORT: u16 = 1455;
const CODEX_CALLBACK_FALLBACK_PORT: u16 = 1457;
const CODEX_CALLBACK_PATH: &str = "/auth/callback";

async fn do_oauth_flow(
    http_client: Arc<dyn HttpClient>,
    cx: &AsyncApp,
) -> Result<CodexCredentials> {
    // Start the callback server FIRST so the redirect URI is ready
    let (redirect_uri, callback_rx) =
        oauth_callback_server::start_oauth_callback_server_with_config(
            oauth_callback_server::OAuthCallbackServerConfig {
                host: CODEX_CALLBACK_HOST,
                preferred_port: CODEX_CALLBACK_PORT,
                fallback_port: Some(CODEX_CALLBACK_FALLBACK_PORT),
                path: CODEX_CALLBACK_PATH,
            },
        )
        .context("Failed to start OAuth callback server")?;

    // PKCE verifier: 32 random bytes → base64url (no padding)
    let mut verifier_bytes = [0u8; 32];
    rand::rng().fill_bytes(&mut verifier_bytes);
    let verifier = URL_SAFE_NO_PAD.encode(verifier_bytes);

    // PKCE challenge: SHA-256(verifier) → base64url
    let mut hasher = Sha256::new();
    hasher.update(verifier.as_bytes());
    let challenge = URL_SAFE_NO_PAD.encode(hasher.finalize().as_slice());

    // CSRF state: 16 random bytes → hex string
    let mut state_bytes = [0u8; 16];
    rand::rng().fill_bytes(&mut state_bytes);
    let oauth_state: String = state_bytes.iter().map(|b| format!("{b:02x}")).collect();

    let mut auth_url = url::Url::parse(OPENAI_AUTHORIZE_URL).expect("valid base URL");
    auth_url
        .query_pairs_mut()
        .append_pair("client_id", CLIENT_ID)
        .append_pair("redirect_uri", &redirect_uri)
        // Deliberately excludes `api.connectors.read api.connectors.invoke`
        // (which Codex CLI requests): extra scopes inflate the
        // access-token JWT, and the serialized credentials must fit within
        // Windows Credential Manager's 2560-byte blob limit
        // (CRED_MAX_CREDENTIAL_BLOB_SIZE). See #58541.
        .append_pair("scope", "openid profile email offline_access")
        .append_pair("response_type", "code")
        .append_pair("code_challenge", &challenge)
        .append_pair("code_challenge_method", "S256")
        .append_pair("id_token_add_organizations", "true")
        .append_pair("state", &oauth_state)
        .append_pair("codex_cli_simplified_flow", "true")
        .append_pair("originator", "zed");

    // Open browser AFTER the listener is ready
    cx.update(|cx| cx.open_url(auth_url.as_str()));

    // Await the callback
    let callback = callback_rx
        .await
        .map_err(|_| anyhow!("OAuth callback was cancelled"))?
        .context("OAuth callback failed")?;

    // Validate CSRF state
    if callback.state != oauth_state {
        return Err(anyhow!("OAuth state mismatch"));
    }

    let tokens = exchange_code(&http_client, &callback.code, &verifier, &redirect_uri)
        .await
        .context("Token exchange failed")?;

    let jwt = tokens
        .id_token
        .as_deref()
        .unwrap_or(tokens.access_token.as_str());
    let claims = extract_jwt_claims(jwt);

    Ok(CodexCredentials {
        access_token: tokens.access_token,
        refresh_token: tokens.refresh_token,
        expires_at_ms: now_ms().saturating_add(tokens.expires_in.saturating_mul(1000)),
        account_id: claims.account_id,
        email: claims.email.or(tokens.email),
    })
}

async fn exchange_code(
    client: &Arc<dyn HttpClient>,
    code: &str,
    verifier: &str,
    redirect_uri: &str,
) -> Result<TokenResponse> {
    let body = form_urlencoded::Serializer::new(String::new())
        .append_pair("grant_type", "authorization_code")
        .append_pair("client_id", CLIENT_ID)
        .append_pair("code", code)
        .append_pair("redirect_uri", redirect_uri)
        .append_pair("code_verifier", verifier)
        .finish();

    Ok(request_tokens(client, body).await?)
}

async fn request_tokens(
    client: &Arc<dyn HttpClient>,
    body: String,
) -> Result<TokenResponse, SubscriptionError> {
    let request = HttpRequest::builder()
        .method(Method::POST)
        .uri(OPENAI_TOKEN_URL)
        .header("Content-Type", "application/x-www-form-urlencoded")
        .body(AsyncBody::from(body))
        .map_err(|_| SubscriptionError::SignIn)?;
    let mut response = client
        .send(request)
        .await
        .map_err(|_| SubscriptionError::Connection)?;
    if !response.status().is_success() {
        return Err(SubscriptionError::Http(response.status()));
    }
    let mut body = Vec::new();
    smol::io::AsyncReadExt::read_to_end(response.body_mut(), &mut body)
        .await
        .map_err(|_| SubscriptionError::ResponseRead)?;
    serde_json::from_slice(&body).map_err(|_| SubscriptionError::InvalidResponse)
}

/// Waits up to [`MODEL_CATALOG_WAIT_TIMEOUT`] for a model catalog refresh.
///
/// A slower refresh is left running and replaces the available models once it
/// completes, so a slow catalog never holds up authentication or sign-in.
async fn wait_for_model_catalog(refresh: Task<Result<(), Arc<anyhow::Error>>>, cx: &mut AsyncApp) {
    let mut refresh = refresh.fuse();
    let mut wait_timeout = cx
        .background_executor()
        .timer(MODEL_CATALOG_WAIT_TIMEOUT)
        .fuse();
    futures::select! {
        result = refresh => log_model_catalog_error(result),
        () = wait_timeout => {
            cx.spawn(async move |_| log_model_catalog_error(refresh.await))
                .detach();
        }
    }
}

fn log_model_catalog_error(result: Result<(), Arc<anyhow::Error>>) {
    if let Err(error) = result {
        log::warn!("Failed to refresh ChatGPT models: {error:#}");
    }
}

async fn refresh_token(
    client: &Arc<dyn HttpClient>,
    refresh_token: &str,
) -> Result<CodexCredentials, SubscriptionError> {
    let body = form_urlencoded::Serializer::new(String::new())
        .append_pair("grant_type", "refresh_token")
        .append_pair("client_id", CLIENT_ID)
        .append_pair("refresh_token", refresh_token)
        .finish();

    let tokens = request_tokens(client, body).await?;
    let jwt = tokens
        .id_token
        .as_deref()
        .unwrap_or(tokens.access_token.as_str());
    let claims = extract_jwt_claims(jwt);

    Ok(CodexCredentials {
        access_token: tokens.access_token,
        refresh_token: tokens.refresh_token,
        expires_at_ms: now_ms().saturating_add(tokens.expires_in.saturating_mul(1000)),
        account_id: claims.account_id,
        email: claims.email.or(tokens.email),
    })
}

struct JwtClaims {
    account_id: Option<String>,
    email: Option<String>,
}

/// Extract claims from a JWT payload (base64url middle segment).
/// Extracts `chatgpt_account_id` from three possible locations (matching Roo Code's
/// implementation) and the `email` claim.
fn extract_jwt_claims(jwt: &str) -> JwtClaims {
    let Some(payload_b64) = jwt.split('.').nth(1) else {
        return JwtClaims {
            account_id: None,
            email: None,
        };
    };
    let Ok(payload) = URL_SAFE_NO_PAD.decode(payload_b64) else {
        return JwtClaims {
            account_id: None,
            email: None,
        };
    };
    let Ok(claims) = serde_json::from_slice::<serde_json::Value>(&payload) else {
        return JwtClaims {
            account_id: None,
            email: None,
        };
    };

    let account_id = claims
        .get("chatgpt_account_id")
        .and_then(|v| v.as_str())
        .or_else(|| {
            claims
                .get("https://api.openai.com/auth")
                .and_then(|v| v.get("chatgpt_account_id"))
                .and_then(|v| v.as_str())
        })
        .or_else(|| {
            claims
                .get("organizations")
                .and_then(|v| v.as_array())
                .and_then(|arr| arr.first())
                .and_then(|org| org.get("id"))
                .and_then(|v| v.as_str())
        })
        .map(|s| s.to_owned());

    let email = claims
        .get("email")
        .and_then(|v| v.as_str())
        .map(|s| s.to_owned());

    JwtClaims { account_id, email }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or_else(|err| {
            log::error!("System clock is before UNIX epoch: {err}");
            0
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{AppContext as _, TestAppContext};
    use http_client::FakeHttpClient;
    use language_model::DEFAULT_MODEL_CONCURRENCY;
    use parking_lot::Mutex;
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn subscription_request_sends_image_bytes_with_text() -> Result<()> {
        use language_model::{
            LanguageModelImage, LanguageModelImageExt, LanguageModelRequestMessage, MessageContent,
            Role,
        };
        let png = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";
        let image =
            LanguageModelImage::from_base64_image(png, "image/png")?.context("test image")?;
        let expected = image.to_base64_url();
        let request = codex_responses_request(
            &ChatGptModel::Gpt55,
            LanguageModelRequest {
                messages: vec![LanguageModelRequestMessage {
                    role: Role::User,
                    content: vec![
                        MessageContent::Text("Describe this".into()),
                        MessageContent::Image(image),
                    ],
                    cache: false,
                    reasoning_details: None,
                }],
                ..Default::default()
            },
        )?;
        let wire = serde_json::to_value(request)?;
        let content = wire
            .pointer("/input/0/content")
            .and_then(|value| value.as_array())
            .context("user content")?;
        assert!(
            content
                .iter()
                .any(|item| item["type"] == "input_text" && item["text"] == "Describe this")
        );
        assert!(
            content
                .iter()
                .any(|item| item["type"] == "input_image" && item["image_url"] == expected)
        );
        Ok(())
    }

    #[gpui::test]
    async fn subscription_quota_is_bound_to_the_signed_in_account(cx: &mut TestAppContext) {
        let http = FakeHttpClient::create(|request| async move {
            assert_eq!(request.method(), Method::GET);
            assert_eq!(
                request.uri().to_string(),
                "https://chatgpt.com/backend-api/wham/usage"
            );
            assert_eq!(
                request
                    .headers()
                    .get("chatgpt-account-id")
                    .and_then(|value| value.to_str().ok()),
                Some("fixture")
            );
            assert!(request.headers().contains_key("authorization"));
            Ok(http_client::Response::builder().status(200).body(AsyncBody::from(
                serde_json::json!({
                    "account_id":"fixture", "plan_type":"plus",
                    "rate_limit":{"primary_window":{"used_percent":17,"limit_window_seconds":18000,"reset_at":1730947200},
                                  "secondary_window":{"used_percent":0,"limit_window_seconds":604800}},
                    "additional_rate_limits":[{"limit_name":"Review", "rate_limit":{"primary_window":{"used_percent":57.5}}}],
                    "credits":{"balance":"1.50"}
                }).to_string()))?)
        });
        let mut credentials = make_fresh_credentials();
        credentials.account_id = Some("fixture".into());
        let state = make_state(http, Some(credentials), cx);
        let quota = cx
            .update(|cx| account_quota(&state, cx))
            .await
            .expect("reported quota");
        assert_eq!(quota.plan.as_deref(), Some("plus"));
        assert_eq!(quota.windows.len(), 3);
        assert_eq!(
            quota.windows.first().and_then(|window| window.resets_at),
            Some(1730947200)
        );
        assert_eq!(
            quota
                .windows
                .last()
                .and_then(|window| window.name.as_deref()),
            Some("Review")
        );
        assert_eq!(quota.credits, Some(1.5));
        let stale = cx.update(|cx| account_quota(&state, cx));
        state
            .update(cx, |state, cx| state.sign_out(cx))
            .await
            .expect("sign out");
        assert_eq!(stale.await, Err(SubscriptionError::SessionChanged));
    }

    #[test]
    fn subscription_quota_ignores_invalid_fields_and_rejects_other_accounts() -> Result<()> {
        let body = br#"{"account_id":"a","plan_type":"pro","rate_limit":{"limit_reached":true,"primary_window":{"used_percent":-5},"secondary_window":{"used_percent":140}},"credits":{"balance":"nan"}}"#;
        assert_eq!(
            parse_quota(body, Some("b")),
            Err(SubscriptionError::SessionChanged)
        );
        let quota = parse_quota(body, Some("a"))?;
        assert!(quota.exhausted && quota.windows.is_empty() && quota.credits.is_none());
        assert_eq!(
            parse_quota(b"not json", None),
            Err(SubscriptionError::InvalidResponse)
        );
        Ok(())
    }

    #[gpui::test]
    async fn subscription_quota_times_out_without_interrupting_chat(cx: &mut TestAppContext) {
        let client = FakeHttpClient::create(|_| futures::future::pending());
        let state = make_state(client, Some(make_fresh_credentials()), cx);
        let pending = cx.update(|cx| account_quota(&state, cx));
        cx.run_until_parked();
        cx.executor().advance_clock(Duration::from_secs(9));
        assert_eq!(pending.await, Err(SubscriptionError::TimedOut));
        assert!(state.read_with(cx, |state, _| state.is_authenticated()));
    }

    #[gpui::test]
    async fn test_concurrent_refresh_deduplicates(cx: &mut TestAppContext) {
        let refresh_count = Arc::new(AtomicUsize::new(0));
        let refresh_count_clone = refresh_count.clone();

        let http_client = FakeHttpClient::create(move |_request| {
            let refresh_count = refresh_count_clone.clone();
            async move {
                refresh_count.fetch_add(1, Ordering::SeqCst);
                let body = fake_token_response();
                Ok(http_client::Response::builder()
                    .status(200)
                    .body(http_client::AsyncBody::from(body))?)
            }
        });

        let http: Arc<dyn HttpClient> = http_client;
        let state = make_state(http.clone(), Some(make_expired_credentials()), cx);

        let weak_state = cx.read(|_cx| state.downgrade());

        // Spawn two concurrent refresh attempts.
        let weak1 = weak_state.clone();
        let http1 = http.clone();
        let task1 =
            cx.spawn(async move |mut cx| get_fresh_credentials(&weak1, &http1, &mut cx).await);

        let weak2 = weak_state.clone();
        let http2 = http.clone();
        let task2 =
            cx.spawn(async move |mut cx| get_fresh_credentials(&weak2, &http2, &mut cx).await);

        // Drive both to completion.
        cx.run_until_parked();
        let result1 = task1.await;
        let result2 = task2.await;

        assert!(result1.is_ok(), "first refresh should succeed");
        assert!(result2.is_ok(), "second refresh should succeed");
        assert_eq!(result1.unwrap().access_token, "fresh_access");
        assert_eq!(result2.unwrap().access_token, "fresh_access");
        assert_eq!(
            refresh_count.load(Ordering::SeqCst),
            1,
            "refresh_token should only be called once despite two concurrent callers"
        );
    }

    #[gpui::test]
    async fn test_fresh_credentials_skip_refresh(cx: &mut TestAppContext) {
        let refresh_count = Arc::new(AtomicUsize::new(0));
        let refresh_count_clone = refresh_count.clone();

        let http_client = FakeHttpClient::create(move |_request| {
            let refresh_count = refresh_count_clone.clone();
            async move {
                refresh_count.fetch_add(1, Ordering::SeqCst);
                let body = fake_token_response();
                Ok(http_client::Response::builder()
                    .status(200)
                    .body(http_client::AsyncBody::from(body))?)
            }
        });

        let http: Arc<dyn HttpClient> = http_client;
        let state = make_state(http.clone(), Some(make_fresh_credentials()), cx);

        let weak_state = cx.read(|_cx| state.downgrade());

        let weak = weak_state.clone();
        let http_clone = http.clone();
        let result = cx
            .spawn(async move |mut cx| get_fresh_credentials(&weak, &http_clone, &mut cx).await)
            .await;

        assert!(result.is_ok());
        assert_eq!(result.unwrap().access_token, "fresh_access");
        assert_eq!(
            refresh_count.load(Ordering::SeqCst),
            0,
            "no refresh should happen when credentials are fresh"
        );
    }

    #[gpui::test]
    async fn test_no_credentials_returns_no_api_key(cx: &mut TestAppContext) {
        let http_client = FakeHttpClient::create(|_| async {
            Ok(http_client::Response::builder()
                .status(200)
                .body(http_client::AsyncBody::default())?)
        });

        let http: Arc<dyn HttpClient> = http_client;
        let state = make_state(http.clone(), None, cx);

        let weak_state = cx.read(|_cx| state.downgrade());

        let weak = weak_state.clone();
        let http_clone = http.clone();
        let result = cx
            .spawn(async move |mut cx| get_fresh_credentials(&weak, &http_clone, &mut cx).await)
            .await;

        assert!(matches!(
            result.map_err(LanguageModelCompletionError::from),
            Err(LanguageModelCompletionError::NoApiKey { .. })
        ));
    }

    #[gpui::test]
    async fn test_fatal_refresh_clears_auth_state(cx: &mut TestAppContext) {
        let http_client = FakeHttpClient::create(move |_request| async move {
            Ok(http_client::Response::builder()
                .status(401)
                .body(http_client::AsyncBody::from(r#"{"error":"invalid_grant"}"#))?)
        });

        let http: Arc<dyn HttpClient> = http_client;
        let state = make_state(http.clone(), Some(make_expired_credentials()), cx);

        let weak_state = cx.read(|_cx| state.downgrade());

        let weak = weak_state.clone();
        let http_clone = http.clone();
        let result = cx
            .spawn(async move |mut cx| get_fresh_credentials(&weak, &http_clone, &mut cx).await)
            .await;

        cx.run_until_parked();

        assert!(result.is_err(), "fatal refresh should return an error");
        cx.read(|cx| {
            let s = state.read(cx);
            assert!(
                s.credentials.is_none(),
                "credentials should be cleared on fatal refresh failure"
            );
            assert!(
                s.last_auth_error.is_some(),
                "last_auth_error should be set on fatal refresh failure"
            );
        });
    }

    #[gpui::test]
    async fn test_transient_refresh_keeps_credentials(cx: &mut TestAppContext) {
        let http_client = FakeHttpClient::create(move |_request| async move {
            Ok(http_client::Response::builder()
                .status(500)
                .body(http_client::AsyncBody::from("Internal Server Error"))?)
        });

        let http: Arc<dyn HttpClient> = http_client;
        let state = make_state(http.clone(), Some(make_expired_credentials()), cx);

        let weak_state = cx.read(|_cx| state.downgrade());

        let weak = weak_state.clone();
        let http_clone = http.clone();
        let result = cx
            .spawn(async move |mut cx| get_fresh_credentials(&weak, &http_clone, &mut cx).await)
            .await;

        cx.run_until_parked();

        assert!(result.is_err(), "transient refresh should return an error");
        cx.read(|cx| {
            let s = state.read(cx);
            assert!(
                s.credentials.is_some(),
                "credentials should be kept on transient refresh failure"
            );
            assert!(
                s.last_auth_error.is_none(),
                "last_auth_error should not be set on transient refresh failure"
            );
        });
    }

    #[gpui::test]
    async fn test_cancel_sign_in_drops_pending_task(cx: &mut TestAppContext) {
        let http: Arc<dyn HttpClient> = FakeHttpClient::create(|_| async {
            Ok(http_client::Response::builder()
                .status(200)
                .body(http_client::AsyncBody::default())?)
        });
        let state = make_state(http, None, cx);
        let (continue_sign_in_tx, continue_sign_in_rx) = futures::channel::oneshot::channel::<()>();

        state.update(cx, |state, cx| {
            let task = cx.spawn(async move |_this, _cx| {
                continue_sign_in_rx.await?;
                anyhow::Ok(())
            });
            state.sign_in_state = SignInState::Authorizing(task);
        });

        cx.read(|cx| assert!(state.read(cx).is_signing_in()));
        state.update(cx, |state, cx| state.cancel_sign_in(cx));
        cx.run_until_parked();
        cx.read(|cx| assert!(!state.read(cx).is_signing_in()));
        assert!(
            continue_sign_in_tx.send(()).is_err(),
            "canceling sign-in should drop the task"
        );
    }

    #[gpui::test]
    async fn test_sign_in_task_remains_alive_while_persisting_credentials(cx: &mut TestAppContext) {
        let http: Arc<dyn HttpClient> = FakeHttpClient::create(|_| async {
            Ok(http_client::Response::builder()
                .status(200)
                .body(http_client::AsyncBody::default())?)
        });
        let state = make_state(http, None, cx);
        let (begin_persisting_tx, begin_persisting_rx) = futures::channel::oneshot::channel::<()>();
        let (finish_persisting_tx, finish_persisting_rx) =
            futures::channel::oneshot::channel::<()>();

        state.update(cx, |state, cx| {
            let task = cx.spawn(async move |this, cx| {
                begin_persisting_rx.await?;
                this.update(cx, |state, cx| {
                    state.begin_persisting_credentials(cx);
                })?;
                finish_persisting_rx.await?;
                this.update(cx, |state, cx| {
                    state.sign_in_state = SignInState::Idle;
                    cx.notify();
                })?;
                anyhow::Ok(())
            });
            state.sign_in_state = SignInState::Authorizing(task);
        });

        begin_persisting_tx
            .send(())
            .expect("sign-in task should be waiting to persist credentials");
        cx.run_until_parked();
        cx.read(|cx| {
            let state = state.read(cx);
            assert!(state.is_signing_in());
            assert!(!state.is_sign_in_cancellable());
        });

        state.update(cx, |state, cx| state.cancel_sign_in(cx));
        cx.run_until_parked();
        cx.read(|cx| assert!(state.read(cx).is_signing_in()));

        finish_persisting_tx
            .send(())
            .expect("sign-in task should still be persisting credentials");
        cx.run_until_parked();
        cx.read(|cx| assert!(!state.read(cx).is_signing_in()));
    }

    #[gpui::test]
    async fn test_sign_out_during_refresh_discards_result(cx: &mut TestAppContext) {
        let (gate_tx, gate_rx) = futures::channel::oneshot::channel::<()>();
        let gate_rx = Arc::new(Mutex::new(Some(gate_rx)));
        let gate_rx_clone = gate_rx.clone();

        let http_client = FakeHttpClient::create(move |_request| {
            let gate_rx = gate_rx_clone.clone();
            async move {
                // Wait until the gate is opened, simulating a slow network.
                let rx = gate_rx.lock().take();
                if let Some(rx) = rx {
                    let _ = rx.await;
                }
                let body = fake_token_response();
                Ok(http_client::Response::builder()
                    .status(200)
                    .body(http_client::AsyncBody::from(body))?)
            }
        });

        let http: Arc<dyn HttpClient> = http_client;
        let state = make_state(http.clone(), Some(make_expired_credentials()), cx);

        let weak_state = cx.read(|_cx| state.downgrade());

        // Start a refresh
        let weak = weak_state.clone();
        let http_clone = http.clone();
        let refresh_task =
            cx.spawn(async move |mut cx| get_fresh_credentials(&weak, &http_clone, &mut cx).await);

        cx.run_until_parked();

        // Sign out while the refresh is in-flight
        state.update(cx, |state, cx| {
            state.sign_out(cx).detach();
        });
        cx.run_until_parked();

        // Now let the refresh respond by opening the gate
        let _ = gate_tx.send(());
        cx.run_until_parked();

        let result = refresh_task.await;
        assert!(result.is_err(), "refresh should fail after sign-out");

        cx.read(|cx| {
            let s = state.read(cx);
            assert!(
                s.credentials.is_none(),
                "sign-out should have cleared credentials"
            );
        });
    }

    #[gpui::test]
    async fn test_subscription_does_not_send_queued_request_after_sign_out(
        cx: &mut TestAppContext,
    ) {
        let sends = Arc::new(AtomicUsize::new(0));
        let http = FakeHttpClient::create({
            let sends = sends.clone();
            move |_| {
                sends.fetch_add(1, Ordering::SeqCst);
                async { recovered_catalog_response() }
            }
        });
        let state = make_state(http, Some(make_fresh_credentials()), cx);
        let limiter = RateLimiter::new(1);
        let held = limiter
            .stream(async { Ok(futures::stream::empty::<()>()) })
            .await
            .expect("hold slot");
        let request = stream_completion(
            &ChatGptModel::Gpt55,
            &state,
            &limiter,
            LanguageModelRequest::default(),
            &cx.to_async(),
        );
        cx.run_until_parked();
        state
            .update(cx, |state, cx| state.sign_out(cx))
            .await
            .expect("sign out");
        drop(held);
        assert!(request.await.is_err());
        assert_eq!(sends.load(Ordering::SeqCst), 0);
    }

    #[gpui::test]
    async fn test_subscription_retry_loads_account_models_after_fallback(cx: &mut TestAppContext) {
        let requests = Arc::new(AtomicUsize::new(0));
        let http = FakeHttpClient::create({
            let requests = requests.clone();
            move |_| {
                let attempt = requests.fetch_add(1, Ordering::SeqCst);
                async move {
                    if attempt == 0 {
                        return Ok(http_client::Response::builder()
                            .status(429)
                            .body(AsyncBody::from("private-diagnostic"))?);
                    }
                    recovered_catalog_response()
                }
            }
        });
        let state = make_state(http, Some(make_fresh_credentials()), cx);
        let error = state
            .update(cx, |state, cx| state.refresh_model_catalog(cx))
            .await
            .expect_err("initial 429");
        assert!(!format!("{error:#}").contains("private-diagnostic"));
        state.update(cx, |state, cx| {
            assert_eq!(
                state.model_catalog_error(),
                Some(SubscriptionError::Http(StatusCode::TOO_MANY_REQUESTS))
            );
            assert!(!state.uses_account_models());
            state.retry_model_catalog(cx);
            state.retry_model_catalog(cx);
        });
        cx.run_until_parked();
        cx.read(|cx| {
            let state = state.read(cx);
            assert!(state.is_authenticated());
            assert!(state.uses_account_models());
            assert!(state.model_catalog_error().is_none());
        });
        assert_eq!(requests.load(Ordering::SeqCst), 2);
    }

    #[gpui::test]
    async fn test_subscription_sign_out_during_refresh_write(cx: &mut TestAppContext) {
        let (release, blocked) = futures::channel::oneshot::channel();
        let store = Arc::new(FakeCredentialsProvider::new());
        store.block_write.lock().replace(blocked);
        let http: Arc<dyn HttpClient> = FakeHttpClient::create(|_| async {
            Ok(http_client::Response::builder()
                .status(200)
                .body(AsyncBody::from(fake_token_response()))?)
        });
        let state = make_state_with_credentials_provider(
            http.clone(),
            Some(make_expired_credentials()),
            store.clone(),
            cx,
        );
        let weak = state.downgrade();
        let refresh =
            cx.spawn(async move |mut cx| get_fresh_credentials(&weak, &http, &mut cx).await);
        cx.run_until_parked();
        assert!(store.block_write.lock().is_none());
        let sign_out = state.update(cx, |state, cx| state.sign_out(cx));
        cx.run_until_parked();
        cx.read(|cx| assert!(!state.read(cx).is_authenticated()));
        release.send(()).expect("write is in progress");
        sign_out.await.expect("sign-out should succeed");
        assert!(refresh.await.is_err());
        cx.read(|cx| assert!(!state.read(cx).is_authenticated()));
        assert!(store.storage.lock().is_none());
        let reloaded = cx.new(|cx| {
            State::new(
                FakeHttpClient::create(|_| async { recovered_catalog_response() }),
                store,
                cx,
            )
        });
        cx.run_until_parked();
        cx.read(|cx| assert!(!reloaded.read(cx).is_authenticated()));
    }

    #[gpui::test]
    async fn test_subscription_obsolete_refresh_error_keeps_new_account(cx: &mut TestAppContext) {
        for status in [401, 503] {
            let (release, blocked) = futures::channel::oneshot::channel();
            let blocked = Arc::new(Mutex::new(Some(blocked)));
            let http: Arc<dyn HttpClient> = FakeHttpClient::create(move |_| {
                let blocked = blocked.lock().take();
                async move {
                    if let Some(blocked) = blocked {
                        blocked.await?;
                    }
                    Ok(http_client::Response::builder()
                        .status(status)
                        .body(AsyncBody::from("private-diagnostic"))?)
                }
            });
            let store = Arc::new(FakeCredentialsProvider::new());
            let state = make_state_with_credentials_provider(
                http.clone(),
                Some(make_expired_credentials()),
                store.clone(),
                cx,
            );
            let weak = state.downgrade();
            let obsolete =
                cx.spawn(async move |mut cx| get_fresh_credentials(&weak, &http, &mut cx).await);
            cx.run_until_parked();
            state
                .update(cx, |state, cx| state.sign_out(cx))
                .await
                .expect("sign-out");
            let credentials = make_fresh_credentials();
            let persisted = serde_json::to_vec(&credentials).expect("serialize credentials");
            store
                .storage
                .lock()
                .replace(("Bearer".to_owned(), persisted.clone()));
            state.update(cx, |state, cx| {
                state.auth_generation += 1;
                state.credentials = Some(credentials);
                state.refresh_task = Some(
                    cx.spawn(async |_, _| futures::future::pending().await)
                        .shared(),
                );
            });
            release.send(()).expect("obsolete refresh is still pending");
            assert!(obsolete.await.is_err());
            cx.read(|cx| {
                let state = state.read(cx);
                assert!(state.is_authenticated(), "HTTP {status}");
                assert!(state.refresh_task.is_some(), "HTTP {status}");
                assert!(state.last_auth_error().is_none());
            });
            assert_eq!(
                store.storage.lock().as_ref().map(|(_, bytes)| bytes),
                Some(&persisted)
            );
            let reloaded = cx.new(|cx| {
                State::new(
                    FakeHttpClient::create(|_| async { recovered_catalog_response() }),
                    store,
                    cx,
                )
            });
            cx.run_until_parked();
            cx.read(|cx| assert!(reloaded.read(cx).uses_account_models()));
        }
    }

    #[gpui::test]
    async fn test_subscription_errors_do_not_echo_response_bodies(_cx: &mut TestAppContext) {
        for status in [401, 429, 503, 200] {
            let http: Arc<dyn HttpClient> = FakeHttpClient::create(move |_| async move {
                Ok(http_client::Response::builder()
                    .status(status)
                    .body(AsyncBody::from(
                        r#"{"models":"private-diagnostic","access_token":false}"#,
                    ))?)
            });
            let catalog = list_models(http.as_ref(), &make_fresh_credentials(), "1")
                .await
                .expect_err("invalid model list");
            let refresh = refresh_token(&http, "example")
                .await
                .expect_err("invalid refresh");
            let exchange = exchange_code(&http, "test", "test", "test")
                .await
                .err()
                .expect("invalid exchange");
            for error in [
                format!("{catalog:#?}"),
                format!("{refresh:?}"),
                format!("{exchange:#?}"),
            ] {
                assert!(!error.contains("private-diagnostic"), "HTTP {status}");
            }
        }
    }

    #[gpui::test]
    async fn test_subscription_malformed_stream_does_not_echo_response(cx: &mut TestAppContext) {
        let http = FakeHttpClient::create(|_| async {
            Ok(http_client::Response::builder().status(200).body(AsyncBody::from(
                "data: {\"type\":\"response.output_item.done\",\"output_index\":\"private-diagnostic\"}\n\n",
            ))?)
        });
        let state = make_state(http, Some(make_fresh_credentials()), cx);
        let mut stream = stream_completion(
            &ChatGptModel::Gpt55,
            &state,
            &RateLimiter::new(DEFAULT_MODEL_CONCURRENCY),
            LanguageModelRequest::default(),
            &cx.to_async(),
        )
        .await
        .expect("read stream");
        let error = stream
            .next()
            .await
            .expect("stream error")
            .expect_err("invalid output index");
        assert!(!format!("{error:?}").contains("private-diagnostic"));
    }

    #[gpui::test]
    async fn test_subscription_rejections_are_redacted_and_classified(cx: &mut TestAppContext) {
        use language_model::ProviderErrorCategory;
        for (status, body, expected) in [
            (
                401,
                "private-diagnostic",
                ProviderErrorCategory::Authentication,
            ),
            (429, "private-diagnostic", ProviderErrorCategory::RateLimit),
            (
                402,
                "private-diagnostic",
                ProviderErrorCategory::PaymentRequired,
            ),
            (503, "private-diagnostic", ProviderErrorCategory::Overloaded),
            (
                429,
                r#"{"error":{"type":"usage_limit_reached","message":"private-diagnostic"}}"#,
                ProviderErrorCategory::PaymentRequired,
            ),
            (
                200,
                "data: {\"type\":\"error\",\"error\":{\"type\":\"usage_limit_reached\",\"message\":\"private-diagnostic\"}}\n\n",
                ProviderErrorCategory::PaymentRequired,
            ),
        ] {
            let http: Arc<dyn HttpClient> = FakeHttpClient::create(move |_| async move {
                Ok(http_client::Response::builder()
                    .status(status)
                    .body(AsyncBody::from(body))?)
            });
            let state = make_state(http, Some(make_fresh_credentials()), cx);
            let result = stream_completion(
                &ChatGptModel::Gpt55,
                &state,
                &RateLimiter::new(DEFAULT_MODEL_CONCURRENCY),
                LanguageModelRequest::default(),
                &cx.to_async(),
            )
            .await;
            let error = match result {
                Ok(mut stream) => stream
                    .next()
                    .await
                    .expect("stream event")
                    .expect_err("rejection"),
                Err(error) => error,
            };
            assert!(
                !format!("{error:?}").contains("private-diagnostic"),
                "HTTP {status}"
            );
            if expected == ProviderErrorCategory::PaymentRequired {
                assert!(!error.is_transient());
                assert_eq!(
                    error.to_string().contains("allowance resets"),
                    status != 402
                );
            }
            assert!(
                matches!(error,
                    LanguageModelCompletionError::ProviderRejection { category, provider, .. }
                    if category == expected && provider == PROVIDER_NAME
                ),
                "HTTP {status}"
            );
        }
    }

    #[gpui::test]
    async fn test_sign_out_completes_fully(cx: &mut TestAppContext) {
        let creds_provider = Arc::new(FakeCredentialsProvider::new());
        // Pre-populate the credential store
        creds_provider
            .storage
            .lock()
            .replace(("Bearer".to_string(), b"some-creds".to_vec()));

        let http: Arc<dyn HttpClient> = FakeHttpClient::create(|_| async {
            Ok(http_client::Response::builder()
                .status(200)
                .body(http_client::AsyncBody::default())?)
        });
        let state = make_state_with_credentials_provider(
            http,
            Some(make_fresh_credentials()),
            creds_provider.clone(),
            cx,
        );

        let sign_out_task = state.update(cx, |state, cx| state.sign_out(cx));

        cx.run_until_parked();
        sign_out_task.await.expect("sign-out should succeed");

        assert!(
            creds_provider.storage.lock().is_none(),
            "credential store should be empty after sign-out"
        );
        cx.read(|cx| {
            assert!(
                !state.read(cx).is_authenticated(),
                "state should show not authenticated"
            );
        });
    }

    #[gpui::test]
    async fn test_ephemeral_login_isolated_from_storage(cx: &mut TestAppContext) {
        let storage = Arc::new(FakeCredentialsProvider::new());
        let saved = serde_json::to_vec(&make_fresh_credentials()).expect("fixture");
        storage
            .storage
            .lock()
            .replace(("Bearer".to_string(), saved.clone()));
        let http = FakeHttpClient::create(|_| async { anyhow::bail!("Unexpected model lookup") });
        let state = cx.new(|cx| State::with_storage(http, storage.clone(), true, cx));
        cx.run_until_parked();
        assert!(!state.read_with(cx, |state, _| state.is_authenticated()));
        let mut different = make_fresh_credentials();
        different.email = None;
        for credentials in [Some(different), None] {
            state
                .update(cx, |state, cx| state.change_credentials(credentials, cx))
                .await
                .expect("memory only");
            assert_eq!(
                storage
                    .storage
                    .lock()
                    .as_ref()
                    .map(|(_, bytes)| bytes.clone()),
                Some(saved.clone())
            );
        }
    }

    #[gpui::test]
    async fn test_initial_load_restores_persisted_credentials(cx: &mut TestAppContext) {
        let creds = make_fresh_credentials();
        let creds_json = serde_json::to_vec(&creds).unwrap();
        let creds_provider = Arc::new(FakeCredentialsProvider::new());
        creds_provider
            .storage
            .lock()
            .replace(("Bearer".to_string(), creds_json));

        let http: Arc<dyn HttpClient> = FakeHttpClient::create(|request| async move {
            assert_eq!(
                request.uri().to_string(),
                format!(
                    "https://chatgpt.com/backend-api/codex/models?client_version={MODEL_CATALOG_CLIENT_VERSION}"
                )
            );
            Ok(http_client::Response::builder()
                .status(200)
                .body(http_client::AsyncBody::from(
                    serde_json::json!({
                        "models": [{
                            "slug": "gpt-account-default",
                            "display_name": "Account Default",
                            "default_reasoning_level": "medium",
                            "supported_reasoning_levels": [{
                                "effort": "medium",
                                "description": "Medium"
                            }],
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

        let state = cx.new(|cx| State::new(http.clone(), creds_provider.clone(), cx));

        let load_task = cx
            .read(|cx| state.read(cx).load_task())
            .expect("constructor should start the credentials load");

        cx.run_until_parked();
        load_task.await.expect("load should succeed");

        cx.read(|cx| {
            let state = state.read(cx);
            assert!(state.is_authenticated());
            assert!(state.load_task().is_none());
            assert_eq!(
                state.available_models().first().map(ChatGptModel::id),
                Some("gpt-account-default")
            );
        });

        let state = cx.new(|cx| State::new(http, creds_provider, cx));
        state.update(cx, |state, _| state.auth_generation += 1);
        let load_task = cx
            .read(|cx| state.read(cx).load_task())
            .expect("constructor should start the credentials load");
        cx.run_until_parked();
        load_task.await.expect("stale load should complete");
        cx.read(|cx| {
            let state = state.read(cx);
            assert_eq!(
                state
                    .credentials
                    .as_ref()
                    .map(|creds| creds.access_token.as_str()),
                None
            );
            assert!(state.load_task().is_none());
        });
    }

    #[test]
    fn ultrafast_requests_require_catalog_support() -> Result<()> {
        for (tier, expected) in [("priority", false), ("ultrafast", true)] {
            let catalog: CatalogModel = serde_json::from_value(serde_json::json!({
                "slug": "gpt-6.2-sol",
                "display_name": "GPT-6.2 Sol",
                "visibility": "list",
                "priority": 0,
                "service_tiers": [{"id": tier}],
            }))?;
            let model = ChatGptModel::from(catalog);
            let request = LanguageModelRequest {
                speed: Some(Speed::Ultrafast),
                ..Default::default()
            };
            assert_eq!(model.supports_ultrafast(), expected);
            assert_eq!(
                codex_responses_request(&model, request)?.service_tier,
                expected.then_some(open_ai::ServiceTier::Ultrafast),
            );
        }
        Ok(())
    }

    #[gpui::test]
    async fn test_model_catalog_uses_account_visible_models(cx: &mut TestAppContext) {
        let http_client = FakeHttpClient::create(|request| async move {
            assert_eq!(request.method(), Method::GET);
            assert_eq!(
                request.uri().to_string(),
                "https://chatgpt.com/backend-api/codex/models?client_version=1.2.3"
            );
            assert_eq!(
                request
                    .headers()
                    .get("authorization")
                    .and_then(|value| value.to_str().ok()),
                Some("Bearer fresh_access")
            );
            assert_eq!(
                request
                    .headers()
                    .get("chatgpt-account-id")
                    .and_then(|value| value.to_str().ok()),
                Some("account-123")
            );
            assert_eq!(
                request
                    .headers()
                    .get("originator")
                    .and_then(|value| value.to_str().ok()),
                Some("zed")
            );
            Ok(http_client::Response::builder()
                .status(200)
                .body(http_client::AsyncBody::from(
                    serde_json::json!({
                        "models": [
                            {
                                "slug": "gpt-5.6-sol",
                                "display_name": "GPT-5.6 Sol",
                                "default_reasoning_level": "low",
                                "supported_reasoning_levels": [{
                                    "effort": "low",
                                    "description": "Low"
                                }],
                                "visibility": "hide",
                                "priority": 0,
                                "additional_speed_tiers": ["fast"],
                                "service_tiers": [],
                                "context_window": 372_000,
                                "max_context_window": null,
                                "input_modalities": ["text", "image"]
                            },
                            {
                                "slug": "gpt-5.6-luna",
                                "display_name": "GPT-5.6 Luna",
                                "default_reasoning_level": "medium",
                                "supported_reasoning_levels": [{
                                    "effort": "medium",
                                    "description": "Medium"
                                }],
                                "visibility": "list",
                                "priority": 2,
                                "additional_speed_tiers": [],
                                "service_tiers": [{"id": "priority"}],
                                "context_window": 372_000,
                                "max_context_window": null,
                                "input_modalities": ["text", "image"]
                            },
                            {
                                "slug": "gpt-5.5",
                                "display_name": "GPT-5.5",
                                "default_reasoning_level": "medium",
                                "supported_reasoning_levels": [{
                                    "effort": "medium",
                                    "description": "Medium"
                                }],
                                "visibility": "list",
                                "priority": 1,
                                "additional_speed_tiers": [],
                                "service_tiers": [],
                                "context_window": 272_000,
                                "max_context_window": null,
                                "input_modalities": ["text"]
                            }
                        ]
                    })
                    .to_string(),
                ))?)
        });
        let mut credentials = make_fresh_credentials();
        credentials.account_id = Some("account-123".to_string());
        let state = make_state(http_client, Some(credentials), cx);
        state.update(cx, |state, _cx| {
            state.client_version = "1.2.3".into();
        });

        state
            .update(cx, |state, cx| state.refresh_model_catalog(cx))
            .await
            .expect("model discovery should succeed");

        cx.read(|cx| {
            let state = state.read(cx);
            let model_ids = state
                .available_models()
                .iter()
                .map(ChatGptModel::id)
                .collect::<Vec<_>>();
            assert_eq!(model_ids, ["gpt-5.5", "gpt-5.6-luna"]);
            assert_eq!(
                state.default_model().as_ref().map(ChatGptModel::id),
                Some("gpt-5.5")
            );
            assert_eq!(
                state.default_fast_model().as_ref().map(ChatGptModel::id),
                Some("gpt-5.6-luna")
            );
            let default_model = state
                .available_models()
                .iter()
                .find(|model| model.id() == "gpt-5.5")
                .expect("default model should be present");
            let fast_model = state
                .available_models()
                .iter()
                .find(|model| model.id() == "gpt-5.6-luna")
                .expect("fast model should be present");
            assert!(!default_model.supports_images());
            assert!(fast_model.supports_priority());
            assert!(state.model_catalog_error().is_none());
        });
    }

    #[gpui::test]
    async fn test_startup_model_catalog_retries_after_transport_failures(cx: &mut TestAppContext) {
        let credentials = make_fresh_credentials();
        let credentials_json =
            serde_json::to_vec(&credentials).expect("credentials should serialize");
        let credentials_provider = Arc::new(FakeCredentialsProvider::new());
        credentials_provider
            .storage
            .lock()
            .replace(("Bearer".to_string(), credentials_json));

        let request_count = Arc::new(AtomicUsize::new(0));
        let http_client = FakeHttpClient::create({
            let request_count = request_count.clone();
            move |request| {
                let attempt = request_count.fetch_add(1, Ordering::SeqCst);
                async move {
                    assert_eq!(request.method(), Method::GET);
                    assert_eq!(request.uri().path(), "/backend-api/codex/models");
                    assert_eq!(
                        request
                            .headers()
                            .get("authorization")
                            .and_then(|value| value.to_str().ok()),
                        Some("Bearer fresh_access")
                    );
                    if attempt == 0 {
                        return Err(anyhow!("DNS resolution failed"));
                    }

                    if attempt == 1 {
                        let disconnected_body = futures::stream::iter([Err::<Vec<u8>, _>(
                            std::io::Error::from(std::io::ErrorKind::ConnectionReset),
                        )])
                        .into_async_read();
                        return Ok(http_client::Response::builder()
                            .status(200)
                            .body(AsyncBody::from_reader(disconnected_body))?);
                    }

                    recovered_catalog_response()
                }
            }
        });

        let state = cx.new(|cx| State::new(http_client, credentials_provider, cx));
        cx.run_until_parked();
        assert_eq!(request_count.load(Ordering::SeqCst), 1);
        cx.read(|cx| {
            let state = state.read(cx);
            assert!(state.is_authenticated());
            assert_eq!(state.available_models(), ChatGptModel::all());
            assert!(
                state
                    .model_catalog_error()
                    .is_some_and(|error| error == SubscriptionError::Connection)
            );
        });

        cx.executor()
            .advance_clock(MODEL_CATALOG_INITIAL_RETRY_DELAY);
        cx.run_until_parked();
        assert_eq!(request_count.load(Ordering::SeqCst), 2);
        cx.read(|cx| {
            assert!(
                state
                    .read(cx)
                    .model_catalog_error()
                    .is_some_and(|error| { error == SubscriptionError::ResponseRead })
            );
        });

        cx.executor().advance_clock(Duration::from_secs(2));
        cx.run_until_parked();
        assert_eq!(request_count.load(Ordering::SeqCst), 3);
        cx.read(|cx| {
            let state = state.read(cx);
            assert!(state.is_authenticated());
            assert!(state.model_catalog_error().is_none());
            assert_eq!(
                state.available_models().first().map(ChatGptModel::id),
                Some("gpt-recovered-model")
            );
        });
    }

    #[gpui::test]
    async fn test_model_catalog_stops_retrying_after_sign_out(cx: &mut TestAppContext) {
        let request_count = Arc::new(AtomicUsize::new(0));
        let http_client = FakeHttpClient::create({
            let request_count = request_count.clone();
            move |_| {
                request_count.fetch_add(1, Ordering::SeqCst);
                async { Err(anyhow!("DNS resolution failed")) }
            }
        });
        let state = make_state(http_client, Some(make_fresh_credentials()), cx);
        let refresh_task = state.update(cx, |state, cx| state.refresh_model_catalog(cx));
        cx.run_until_parked();
        assert_eq!(request_count.load(Ordering::SeqCst), 1);

        state
            .update(cx, |state, cx| state.sign_out(cx))
            .await
            .expect("sign-out should succeed");
        cx.executor()
            .advance_clock(MODEL_CATALOG_INITIAL_RETRY_DELAY);
        cx.run_until_parked();
        refresh_task.await.expect("obsolete refresh should stop");

        assert_eq!(request_count.load(Ordering::SeqCst), 1);
        cx.read(|cx| assert!(state.read(cx).model_catalog_error().is_none()));
    }

    #[gpui::test]
    async fn test_model_catalog_failure_preserves_fallback_models(cx: &mut TestAppContext) {
        let http_client = FakeHttpClient::create(|_| async move {
            Ok(http_client::Response::builder()
                .status(500)
                .body(http_client::AsyncBody::from("backend unavailable"))?)
        });
        let state = make_state(http_client, Some(make_fresh_credentials()), cx);
        let fallback_model_ids = cx.read(|cx| {
            state
                .read(cx)
                .available_models()
                .iter()
                .map(ChatGptModel::id)
                .map(str::to_owned)
                .collect::<Vec<_>>()
        });

        state
            .update(cx, |state, cx| state.refresh_model_catalog(cx))
            .await
            .expect_err("model discovery should fail");

        cx.read(|cx| {
            let state = state.read(cx);
            let model_ids = state
                .available_models()
                .iter()
                .map(ChatGptModel::id)
                .map(str::to_owned)
                .collect::<Vec<_>>();
            assert_eq!(model_ids, fallback_model_ids);
            assert!(state.model_catalog_error().is_some_and(
                |error| error == SubscriptionError::Http(StatusCode::INTERNAL_SERVER_ERROR)
            ));
        });
    }

    #[gpui::test]
    async fn test_model_catalog_recovers_after_request_timeout(cx: &mut TestAppContext) {
        let request_count = Arc::new(AtomicUsize::new(0));
        let http_client = FakeHttpClient::create({
            let request_count = request_count.clone();
            move |_| {
                let attempt = request_count.fetch_add(1, Ordering::SeqCst);
                async move {
                    if attempt == 0 {
                        return futures::future::pending().await;
                    }
                    recovered_catalog_response()
                }
            }
        });
        let state = make_state(http_client, Some(make_fresh_credentials()), cx);

        let refresh_task = state.update(cx, |state, cx| state.refresh_model_catalog(cx));
        cx.run_until_parked();
        cx.executor().advance_clock(MODEL_CATALOG_REQUEST_TIMEOUT);
        cx.run_until_parked();

        assert_eq!(request_count.load(Ordering::SeqCst), 1);
        cx.read(|cx| {
            let state = state.read(cx);
            assert_eq!(state.available_models(), ChatGptModel::all());
            assert!(
                state
                    .model_catalog_error()
                    .is_some_and(|error| error == SubscriptionError::TimedOut)
            );
        });

        cx.executor()
            .advance_clock(MODEL_CATALOG_INITIAL_RETRY_DELAY);
        cx.run_until_parked();
        refresh_task.await.expect("model discovery should recover");
        assert_eq!(request_count.load(Ordering::SeqCst), 2);
        cx.read(|cx| {
            let state = state.read(cx);
            assert!(state.model_catalog_error().is_none());
            assert_eq!(
                state.available_models().first().map(ChatGptModel::id),
                Some("gpt-recovered-model")
            );
        });
    }

    #[gpui::test]
    async fn test_slow_model_catalog_does_not_block_initial_load(cx: &mut TestAppContext) {
        let creds_json = serde_json::to_vec(&make_fresh_credentials()).unwrap();
        let creds_provider = Arc::new(FakeCredentialsProvider::new());
        creds_provider
            .storage
            .lock()
            .replace(("Bearer".to_string(), creds_json));

        let (release_catalog, catalog_released) = futures::channel::oneshot::channel::<()>();
        let catalog_released = Arc::new(Mutex::new(Some(catalog_released)));
        let http: Arc<dyn HttpClient> = FakeHttpClient::create(move |_| {
            let catalog_released = catalog_released.lock().take();
            async move {
                if let Some(catalog_released) = catalog_released {
                    catalog_released
                        .await
                        .expect("catalog request should be released");
                }
                Ok(http_client::Response::builder().status(200).body(
                    http_client::AsyncBody::from(
                        serde_json::json!({
                            "models": [{
                                "slug": "gpt-slow-account-model",
                                "display_name": "Slow Account Model",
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
                    ),
                )?)
            }
        });

        let state = cx.new(|cx| State::new(http, creds_provider, cx));
        let load_task = cx
            .read(|cx| state.read(cx).load_task())
            .expect("constructor should start the credentials load");
        let fallback_model_ids = ChatGptModel::all()
            .iter()
            .map(|model| model.id().to_owned())
            .collect::<Vec<_>>();
        let available_model_ids = |cx: &TestAppContext| {
            cx.read(|cx| {
                state
                    .read(cx)
                    .available_models()
                    .iter()
                    .map(|model| model.id().to_owned())
                    .collect::<Vec<_>>()
            })
        };

        cx.run_until_parked();
        cx.executor().advance_clock(MODEL_CATALOG_WAIT_TIMEOUT);
        cx.run_until_parked();
        cx.read(|cx| {
            let state = state.read(cx);
            assert!(
                state.load_task().is_none(),
                "load should finish without waiting for the model catalog"
            );
            assert!(state.is_authenticated());
            assert!(state.model_catalog_error().is_none());
        });
        load_task.await.expect("load should succeed");
        assert_eq!(available_model_ids(cx), fallback_model_ids);

        cx.executor().advance_clock(Duration::from_secs(25));
        release_catalog
            .send(())
            .expect("catalog request should still be pending");
        cx.run_until_parked();

        assert_eq!(available_model_ids(cx), ["gpt-slow-account-model"]);
        cx.read(|cx| assert!(state.read(cx).model_catalog_error().is_none()));
    }

    #[gpui::test]
    async fn test_obsolete_model_catalog_cannot_replace_newer_models(cx: &mut TestAppContext) {
        let (release_obsolete_request, obsolete_request) =
            futures::channel::oneshot::channel::<()>();
        let obsolete_request = Arc::new(Mutex::new(Some(obsolete_request)));
        let request_count = Arc::new(AtomicUsize::new(0));
        let http_client = FakeHttpClient::create({
            let obsolete_request = obsolete_request.clone();
            let request_count = request_count.clone();
            move |_| {
                let obsolete_request = obsolete_request.clone();
                let request_count = request_count.clone();
                async move {
                    let request_index = request_count.fetch_add(1, Ordering::SeqCst);
                    if request_index == 0 {
                        let receiver = obsolete_request.lock().take();
                        if let Some(receiver) = receiver {
                            receiver.await.expect("obsolete request should be released");
                        }
                    }
                    let model_id = if request_index == 0 {
                        "obsolete-model"
                    } else {
                        "current-model"
                    };
                    Ok(http_client::Response::builder().status(200).body(
                        http_client::AsyncBody::from(
                            serde_json::json!({
                                "models": [{
                                    "slug": model_id,
                                    "display_name": model_id,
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
                        ),
                    )?)
                }
            }
        });
        let state = make_state(http_client, Some(make_fresh_credentials()), cx);

        let obsolete_refresh = state.update(cx, |state, cx| state.refresh_model_catalog(cx));
        cx.run_until_parked();
        state
            .update(cx, |state, cx| state.refresh_model_catalog(cx))
            .await
            .expect("newer model discovery should succeed");
        release_obsolete_request
            .send(())
            .expect("obsolete request should remain connected");
        obsolete_refresh
            .await
            .expect("obsolete model discovery may still complete");

        cx.read(|cx| {
            assert_eq!(
                state
                    .read(cx)
                    .available_models()
                    .first()
                    .map(ChatGptModel::id),
                Some("current-model")
            );
        });
    }

    #[gpui::test]
    async fn test_server_side_compaction_streams_from_codex_responses(cx: &mut TestAppContext) {
        let compaction_request_count = Arc::new(AtomicUsize::new(0));
        let http_client = FakeHttpClient::create({
            let compaction_request_count = compaction_request_count.clone();
            move |request| {
                let compaction_request_count = compaction_request_count.clone();
                async move {
                    assert_eq!(
                        request.uri().to_string(),
                        "https://chatgpt.com/backend-api/codex/responses"
                    );
                    assert_eq!(
                        request
                            .headers()
                            .get("authorization")
                            .and_then(|value| value.to_str().ok()),
                        Some("Bearer fresh_access")
                    );
                    assert_eq!(
                        request
                            .headers()
                            .get("chatgpt-account-id")
                            .and_then(|value| value.to_str().ok()),
                        Some("account-123")
                    );
                    assert_eq!(
                        request
                            .headers()
                            .get("session-id")
                            .and_then(|value| value.to_str().ok()),
                        Some("thread-123")
                    );
                    assert_eq!(
                        request
                            .headers()
                            .get("thread-id")
                            .and_then(|value| value.to_str().ok()),
                        Some("thread-123")
                    );
                    let mut request_body = String::new();
                    smol::io::AsyncReadExt::read_to_string(
                        &mut request.into_body(),
                        &mut request_body,
                    )
                    .await?;
                    let request_body: serde_json::Value = serde_json::from_str(&request_body)?;
                    assert_eq!(
                        request_body["context_management"],
                        serde_json::json!([{
                            "type": "compaction",
                            "compact_threshold": 100_000,
                        }])
                    );
                    compaction_request_count.fetch_add(1, Ordering::SeqCst);
                    Ok(http_client::Response::builder()
                        .status(200)
                        .body(http_client::AsyncBody::from(compaction_response_stream()))?)
                }
            }
        });

        let http: Arc<dyn HttpClient> = http_client;
        let mut credentials = make_fresh_credentials();
        credentials.account_id = Some("account-123".to_string());
        let state = make_state(http, Some(credentials), cx);
        let language_model = language_model(&ChatGptModel::Gpt55);
        assert!(language_model.supports_server_side_compaction());
        assert!(language_model.supports_explicit_compaction());
        let request_limiter = RateLimiter::new(DEFAULT_MODEL_CONCURRENCY);

        let request = LanguageModelRequest {
            messages: vec![language_model::LanguageModelRequestMessage {
                role: language_model::Role::User,
                content: vec![language_model::MessageContent::Text("Hello".into())],
                cache: false,
                reasoning_details: None,
            }],
            compact_at_tokens: Some(100_000),
            thread_id: Some("thread-123".to_string()),
            ..Default::default()
        };
        let async_cx = cx.to_async();
        let events = stream_completion(
            &ChatGptModel::Gpt55,
            &state,
            &request_limiter,
            request,
            &async_cx,
        )
        .await
        .expect("the response stream should start")
        .collect::<Vec<_>>()
        .await;

        assert_eq!(compaction_request_count.load(Ordering::SeqCst), 1);
        assert!(matches!(
            events.first(),
            Some(Ok(LanguageModelCompletionEvent::Compaction(
                language_model::CompactionUpdate::Started
            )))
        ));
        let Some(Ok(LanguageModelCompletionEvent::Compaction(
            language_model::CompactionUpdate::Finished(
                language_model::CompactedContext::ProviderState(compaction_state),
            ),
        ))) = events.get(1)
        else {
            panic!("expected the streamed provider compaction state");
        };
        assert_eq!(compaction_state.provider_id(), &PROVIDER_ID);
        let items = open_ai::responses::provider_compaction_items(&compaction_state, &PROVIDER_ID)
            .expect("the compacted state should parse")
            .expect("the compacted state should be owned by the subscription provider");
        assert_eq!(
            items,
            vec![serde_json::json!({
                "type": "compaction",
                "id": "cmp_1",
                "encrypted_content": "opaque-state",
            })]
        );
    }

    #[gpui::test]
    async fn test_explicit_compaction_streams_with_codex_compaction_trigger(
        cx: &mut TestAppContext,
    ) {
        let http_client = FakeHttpClient::create(move |request| async move {
            assert_eq!(
                request.uri().to_string(),
                "https://chatgpt.com/backend-api/codex/responses"
            );
            assert_eq!(
                request
                    .headers()
                    .get("session-id")
                    .and_then(|value| value.to_str().ok()),
                Some("thread-123")
            );
            assert_eq!(
                request
                    .headers()
                    .get("thread-id")
                    .and_then(|value| value.to_str().ok()),
                Some("thread-123")
            );
            let mut request_body = String::new();
            smol::io::AsyncReadExt::read_to_string(&mut request.into_body(), &mut request_body)
                .await?;
            let request_body: serde_json::Value = serde_json::from_str(&request_body)?;
            assert!(request_body.get("context_management").is_none());
            assert_eq!(
                request_body["input"]
                    .as_array()
                    .and_then(|input| input.last()),
                Some(&serde_json::json!({"type": "compaction_trigger"}))
            );
            Ok(http_client::Response::builder()
                .status(200)
                .body(http_client::AsyncBody::from(compaction_response_stream()))?)
        });

        let http: Arc<dyn HttpClient> = http_client;
        let state = make_state(http, Some(make_fresh_credentials()), cx);
        let request_limiter = RateLimiter::new(DEFAULT_MODEL_CONCURRENCY);
        let request = LanguageModelRequest {
            messages: vec![language_model::LanguageModelRequestMessage {
                role: language_model::Role::User,
                content: vec![language_model::MessageContent::Text("Hello".into())],
                cache: false,
                reasoning_details: None,
            }],
            compact_at_tokens: Some(100_000),
            thread_id: Some("thread-123".to_string()),
            ..Default::default()
        };

        let result = compact(
            &ChatGptModel::Gpt55,
            &state,
            &request_limiter,
            request,
            &cx.to_async(),
        )
        .await
        .expect("manual compaction should succeed");
        let language_model::CompactedContext::ProviderState(compaction_state) = result.context
        else {
            panic!("expected provider compaction state");
        };
        let items = open_ai::responses::provider_compaction_items(&compaction_state, &PROVIDER_ID)
            .expect("the compacted state should parse")
            .expect("the compacted state should be owned by the subscription provider");
        assert_eq!(
            items,
            vec![serde_json::json!({
                "type": "compaction",
                "id": "cmp_1",
                "encrypted_content": "opaque-state",
            })]
        );
    }

    fn compaction_response_stream() -> String {
        let compaction_item = serde_json::json!({
            "type": "compaction",
            "id": "cmp_1",
            "encrypted_content": "opaque-state",
        });
        [
            serde_json::json!({
                "type": "response.output_item.added",
                "output_index": 0,
                "item": compaction_item,
            }),
            serde_json::json!({
                "type": "response.output_item.done",
                "output_index": 0,
                "item": compaction_item,
            }),
            serde_json::json!({
                "type": "response.completed",
                "response": {
                    "status": "completed",
                    "output": [],
                },
            }),
        ]
        .into_iter()
        .map(|event| format!("data: {event}\n\n"))
        .collect()
    }

    struct FakeCredentialsProvider {
        storage: Mutex<Option<(String, Vec<u8>)>>,
        block_write: Mutex<Option<futures::channel::oneshot::Receiver<()>>>,
    }

    impl FakeCredentialsProvider {
        fn new() -> Self {
            Self {
                storage: Mutex::new(None),
                block_write: Mutex::new(None),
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
            Box::pin(async move {
                let blocked = self.block_write.lock().take();
                if let Some(blocked) = blocked {
                    blocked.await?;
                }
                self.storage
                    .lock()
                    .replace((username.to_string(), password.to_vec()));
                Ok(())
            })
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

    fn make_state(
        http_client: Arc<dyn HttpClient>,
        credentials: Option<CodexCredentials>,
        cx: &mut TestAppContext,
    ) -> Entity<State> {
        make_state_with_credentials_provider(
            http_client,
            credentials,
            Arc::new(FakeCredentialsProvider::new()),
            cx,
        )
    }

    fn make_state_with_credentials_provider(
        http_client: Arc<dyn HttpClient>,
        credentials: Option<CodexCredentials>,
        credentials_provider: Arc<dyn CredentialsProvider>,
        cx: &mut TestAppContext,
    ) -> Entity<State> {
        cx.new(|_cx| State {
            credentials,
            sign_in_state: SignInState::Idle,
            refresh_task: None,
            credential_change: None,
            session_only: false,
            load_task: None,
            credentials_provider,
            http_client,
            client_version: "0.0.0".into(),
            available_models: ChatGptModel::all(),
            auth_generation: 0,
            model_catalog_generation: 0,
            last_auth_error: None,
            last_model_catalog_error: None,
        })
    }

    fn make_expired_credentials() -> CodexCredentials {
        CodexCredentials {
            access_token: "old_access".to_string(),
            refresh_token: "old_refresh".to_string(),
            expires_at_ms: 0,
            account_id: None,
            email: None,
        }
    }

    fn make_fresh_credentials() -> CodexCredentials {
        CodexCredentials {
            access_token: "fresh_access".to_string(),
            refresh_token: "fresh_refresh".to_string(),
            expires_at_ms: now_ms() + 3_600_000,
            account_id: None,
            email: None,
        }
    }

    fn fake_token_response() -> String {
        serde_json::json!({
            "access_token": "fresh_access",
            "refresh_token": "fresh_refresh",
            "expires_in": 3600
        })
        .to_string()
    }

    fn recovered_catalog_response() -> Result<http_client::Response<AsyncBody>> {
        Ok(http_client::Response::builder()
            .status(200)
            .body(AsyncBody::from(
                serde_json::json!({
                    "models": [{
                        "slug": "gpt-recovered-model",
                        "display_name": "Recovered Model",
                        "visibility": "list",
                        "priority": 0
                    }]
                })
                .to_string(),
            ))?)
    }
}
