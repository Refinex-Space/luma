#[cfg(any(test, feature = "test-support"))]
pub mod test;

pub mod github_account;
mod llm_token;
mod local_proxy;
mod proxy;
pub mod telemetry;
pub mod user;
pub mod zed_urls;

use anyhow::{Context as _, Result, anyhow};
use async_tungstenite::tungstenite::{
    client::IntoClientRequest,
    error::Error as WebsocketError,
    http::{HeaderValue, Request, StatusCode},
};
use clock::SystemClock;
use cloud_api_client::LlmApiToken;
use cloud_api_client::websocket_protocol::MessageToClient;
use cloud_api_client::{ClientApiError, CloudApiClient};
use cloud_api_types::OrganizationId;
use credentials_provider::CredentialsProvider;
use feature_flags::FeatureFlagAppExt as _;
use futures::{
    AsyncReadExt, FutureExt, SinkExt, Stream, StreamExt, TryFutureExt as _, TryStreamExt,
    channel::{mpsc, oneshot},
    future::BoxFuture,
    stream::BoxStream,
};
use gpui::{App, AsyncApp, Entity, Global, Task, TaskExt, WeakEntity, actions};
use http_client::{HttpClient, HttpClientWithUrl, http};
use parking_lot::{Mutex, RwLock};
use postage::{barrier, watch};
use proxy::{connect_proxy_stream, excluded_from_proxy};
use rand::prelude::*;
use release_channel::{AppVersion, ReleaseChannel};
use rpc::proto::{AnyTypedEnvelope, EnvelopedMessage, PeerId, RequestMessage};
use serde::{Deserialize, Serialize};
use settings::{RegisterSetting, Settings, SettingsContent};
use std::cmp;
use std::{
    any::TypeId,
    convert::TryFrom,
    future::Future,
    marker::PhantomData,
    sync::{
        Arc, LazyLock, Weak,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use telemetry::Telemetry;
use thiserror::Error;
use tokio::net::TcpStream;
use url::Url;
use util::{ConnectionResult, ResultExt};

pub use llm_token::*;
pub use local_proxy::LocalProxy;
pub use rpc::*;
pub use telemetry_events::Event;
pub use user::*;

static ZED_SERVER_URL: LazyLock<Option<String>> =
    LazyLock::new(|| std::env::var("ZED_SERVER_URL").ok());
static ZED_RPC_URL: LazyLock<Option<String>> = LazyLock::new(|| std::env::var("ZED_RPC_URL").ok());

pub static IMPERSONATE_LOGIN: LazyLock<Option<String>> = LazyLock::new(|| {
    std::env::var("ZED_IMPERSONATE")
        .ok()
        .filter(|s| !s.is_empty())
});

pub static USE_WEB_LOGIN: LazyLock<bool> = LazyLock::new(|| std::env::var("ZED_WEB_LOGIN").is_ok());

pub static ADMIN_API_TOKEN: LazyLock<Option<String>> = LazyLock::new(|| {
    std::env::var("ZED_ADMIN_API_TOKEN")
        .ok()
        .filter(|s| !s.is_empty())
});

pub static ZED_ALWAYS_ACTIVE: LazyLock<bool> =
    LazyLock::new(|| std::env::var("ZED_ALWAYS_ACTIVE").is_ok_and(|e| !e.is_empty()));

pub const INITIAL_RECONNECTION_DELAY: Duration = Duration::from_millis(500);
pub const MAX_RECONNECTION_DELAY: Duration = Duration::from_secs(30);
pub const CONNECTION_TIMEOUT: Duration = Duration::from_secs(20);

actions!(
    client,
    [
        /// Signs in to Zed account.
        SignIn,
        /// Signs out of Zed account.
        SignOut,
        /// Reconnects to the collaboration server.
        Reconnect
    ]
);

#[derive(Deserialize, RegisterSetting)]
pub struct ClientSettings {
    pub server_url: String,
    /// Optional partition for this server's Luma credentials. Changes apply after restart.
    pub credentials_url: Option<String>,
}

impl Settings for ClientSettings {
    fn from_settings(content: &settings::SettingsContent) -> Self {
        if let Some(server_url) = &*ZED_SERVER_URL {
            return Self {
                server_url: server_url.clone(),
                credentials_url: content.credentials_url.clone(),
            };
        }
        Self {
            server_url: content.server_url.clone().unwrap(),
            credentials_url: content.credentials_url.clone(),
        }
    }
}

#[derive(RegisterSetting)]
pub struct CollaborationSettings {
    pub enabled: bool,
}

impl Settings for CollaborationSettings {
    fn from_settings(content: &SettingsContent) -> Self {
        Self {
            enabled: content.enable_collaboration.unwrap_or(false),
        }
    }
}

#[derive(Deserialize, Default, RegisterSetting)]
pub struct ProxySettings {
    pub proxy: Option<String>,
}

impl Settings for ProxySettings {
    fn from_settings(content: &settings::SettingsContent) -> Self {
        Self {
            proxy: content
                .proxy
                .as_deref()
                .map(str::trim)
                .filter(|proxy| !proxy.is_empty())
                .map(ToOwned::to_owned),
        }
    }
}

pub fn init(client: &Arc<Client>, cx: &mut App) {
    let client = Arc::downgrade(client);
    cx.on_action({
        let client = client.clone();
        move |_: &SignOut, cx| {
            if let Some(client) = client.upgrade() {
                cx.spawn(async move |cx| {
                    client.sign_out(cx).await;
                })
                .detach();
            }
        }
    })
    .on_action({
        let client = client;
        move |_: &Reconnect, cx| {
            if let Some(client) = client.upgrade() {
                client.reconnect(&cx.to_async());
            }
        }
    });
}

pub type MessageToClientHandler = Box<dyn Fn(&MessageToClient, &mut App) + Send + Sync + 'static>;

struct GlobalClient(Arc<Client>);

impl Global for GlobalClient {}

pub struct Client {
    id: AtomicU64,
    peer: Arc<Peer>,
    http: Arc<HttpClientWithUrl>,
    cloud_client: Arc<CloudApiClient>,
    telemetry: Arc<Telemetry>,
    credentials_provider: Arc<dyn CredentialsProvider>,
    zed_session: Option<ClientCredentialsProvider>,
    session_generation: AtomicU64,
    state: RwLock<ClientState>,
    handler_set: Mutex<ProtoMessageHandlerSet>,
    message_to_client_handlers: Mutex<Vec<MessageToClientHandler>>,
    sign_out_tx: Mutex<Option<mpsc::UnboundedSender<u64>>>,

    #[cfg(any(test, feature = "test-support"))]
    authenticate:
        RwLock<Option<Box<dyn 'static + Send + Sync + Fn(&AsyncApp) -> Task<Result<Credentials>>>>>,

    #[cfg(any(test, feature = "test-support"))]
    establish_connection: RwLock<
        Option<
            Box<
                dyn 'static
                    + Send
                    + Sync
                    + Fn(
                        &Credentials,
                        &AsyncApp,
                    ) -> Task<Result<Connection, EstablishConnectionError>>,
            >,
        >,
    >,

    #[cfg(any(test, feature = "test-support"))]
    rpc_url: RwLock<Option<Url>>,
}

#[derive(Error, Debug)]
pub enum EstablishConnectionError {
    #[error("upgrade required")]
    UpgradeRequired,
    #[error("unauthorized")]
    Unauthorized,
    #[error("{0}")]
    Other(#[from] anyhow::Error),
    #[error("{0}")]
    InvalidHeaderValue(#[from] async_tungstenite::tungstenite::http::header::InvalidHeaderValue),
    #[error("{0}")]
    Io(#[from] std::io::Error),
    #[error("{0}")]
    Websocket(#[from] async_tungstenite::tungstenite::http::Error),
}

impl From<WebsocketError> for EstablishConnectionError {
    fn from(error: WebsocketError) -> Self {
        if let WebsocketError::Http(response) = &error {
            match response.status() {
                StatusCode::UNAUTHORIZED => return EstablishConnectionError::Unauthorized,
                StatusCode::UPGRADE_REQUIRED => return EstablishConnectionError::UpgradeRequired,
                _ => {}
            }
        }
        EstablishConnectionError::Other(error.into())
    }
}

impl EstablishConnectionError {
    pub fn other(error: impl Into<anyhow::Error> + Send + Sync) -> Self {
        Self::Other(error.into())
    }
}

#[derive(Copy, Clone, Debug, PartialEq)]
pub enum Status {
    SignedOut,
    UpgradeRequired,
    Authenticating,
    Authenticated,
    AuthenticationError,
    Connecting,
    ConnectionError,
    Connected {
        peer_id: PeerId,
        connection_id: ConnectionId,
    },
    ConnectionLost,
    Reauthenticating,
    Reauthenticated,
    Reconnecting,
    ReconnectionError {
        next_reconnection: Instant,
    },
}

impl Status {
    pub fn is_connected(&self) -> bool {
        matches!(self, Self::Connected { .. })
    }

    pub fn was_connected(&self) -> bool {
        matches!(
            self,
            Self::ConnectionLost
                | Self::Reauthenticating
                | Self::Reauthenticated
                | Self::Reconnecting
        )
    }

    /// Returns whether the client is currently connected or was connected at some point.
    pub fn is_or_was_connected(&self) -> bool {
        self.is_connected() || self.was_connected()
    }

    pub fn is_signing_in(&self) -> bool {
        matches!(
            self,
            Self::Authenticating | Self::Reauthenticating | Self::Connecting | Self::Reconnecting
        )
    }

    pub fn is_signed_out(&self) -> bool {
        matches!(self, Self::SignedOut | Self::UpgradeRequired)
    }
}

struct ClientState {
    credentials: Option<Credentials>,
    // Dropping the sender cancels all attempts, even if collaboration is immediately re-enabled.
    collaboration: Option<(barrier::Sender, barrier::Receiver)>,
    collaboration_generation: u64,
    status: (watch::Sender<Status>, watch::Receiver<Status>),
    /// Bumped each time the cloud websocket finishes its handshake. Starts at `0` so
    /// subscribers can distinguish "no connection yet" from a real reconnect.
    cloud_connection_id: (watch::Sender<u64>, watch::Receiver<u64>),
    _reconnect_task: Option<Task<()>>,
    _cloud_connection_task: Option<Task<()>>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Credentials {
    pub user_id: u64,
    pub access_token: String,
}

impl Credentials {
    pub fn authorization_header(&self) -> String {
        format!("{} {}", self.user_id, self.access_token)
    }
}

pub struct ClientCredentialsProvider {
    provider: Arc<dyn CredentialsProvider>,
    key: String,
    marker: std::path::PathBuf,
    operations: futures::lock::Mutex<()>,
}

impl ClientCredentialsProvider {
    pub fn new(cx: &App) -> Self {
        Self::for_settings(
            ClientSettings::get_global(cx),
            paths::data_dir(),
            zed_credentials_provider::system_keychain(),
        )
    }

    fn for_settings(
        settings: &ClientSettings,
        data_dir: &std::path::Path,
        provider: Arc<dyn CredentialsProvider>,
    ) -> Self {
        use sha2::{Digest as _, Sha256};

        // The OS can update/delete every account matching the service key. Never use
        // the original server URL or an arbitrary configured value as that key.
        let mut hash = Sha256::new();
        for part in [
            data_dir.as_os_str().as_encoded_bytes(),
            settings.server_url.as_bytes(),
            settings
                .credentials_url
                .as_deref()
                .unwrap_or_default()
                .as_bytes(),
        ] {
            hash.update((part.len() as u64).to_be_bytes());
            hash.update(part);
        }
        let scope = format!("{:x}", hash.finalize());
        Self {
            provider,
            key: format!("luma://zed-account/{scope}"),
            marker: data_dir.join(format!("zed-session-{scope}")),
            operations: Default::default(),
        }
    }

    async fn read_credentials(&self, cx: &AsyncApp) -> Result<Option<Credentials>> {
        let _guard = self.operations.lock().await;
        let fs = cx.update(|cx| <dyn fs::Fs>::global(cx));
        if IMPERSONATE_LOGIN.is_some() || !fs.is_file(&self.marker).await {
            return Ok(None);
        }
        let Some((user, token)) = self.provider.read_credentials(&self.key, cx).await? else {
            self.remove_marker(&fs).await?;
            return Ok(None);
        };
        match (user.parse(), String::from_utf8(token)) {
            (Ok(user_id), Ok(access_token)) if !access_token.is_empty() => Ok(Some(Credentials {
                user_id,
                access_token,
            })),
            _ => {
                self.remove_marker(&fs).await?;
                Ok(None)
            }
        }
    }

    async fn remove_marker(&self, fs: &Arc<dyn fs::Fs>) -> Result<()> {
        fs.remove_file(
            &self.marker,
            fs::RemoveOptions {
                ignore_if_not_exists: true,
                ..Default::default()
            },
        )
        .await
    }

    async fn write_credentials(&self, credentials: &Credentials, cx: &AsyncApp) -> Result<()> {
        let _guard = self.operations.lock().await;
        let fs = cx.update(|cx| <dyn fs::Fs>::global(cx));
        fs.create_dir(
            self.marker
                .parent()
                .context("missing Luma data directory")?,
        )
        .await?;
        self.remove_marker(&fs).await?;
        self.provider
            .write_credentials(
                &self.key,
                &credentials.user_id.to_string(),
                credentials.access_token.as_bytes(),
                cx,
            )
            .await?;
        if let Err(error) = fs.atomic_write(self.marker.clone(), "1".into()).await {
            self.provider
                .delete_credentials(&self.key, cx)
                .await
                .log_err();
            return Err(error);
        }
        Ok(())
    }

    async fn delete_credentials(&self, cx: &AsyncApp) -> Result<()> {
        let _guard = self.operations.lock().await;
        let fs = cx.update(|cx| <dyn fs::Fs>::global(cx));
        if fs.metadata(&self.marker).await?.is_none() {
            return Ok(());
        }
        let removed = self.remove_marker(&fs).await;
        self.provider.delete_credentials(&self.key, cx).await?;
        removed
    }
}

impl Default for ClientState {
    fn default() -> Self {
        Self {
            credentials: None,
            collaboration: None,
            collaboration_generation: 0,
            status: watch::channel_with(Status::SignedOut),
            cloud_connection_id: watch::channel_with(0),
            _reconnect_task: None,
            _cloud_connection_task: None,
        }
    }
}

pub enum Subscription {
    Entity {
        client: Weak<Client>,
        id: (TypeId, u64),
    },
    Message {
        client: Weak<Client>,
        id: TypeId,
    },
}

impl Drop for Subscription {
    fn drop(&mut self) {
        match self {
            Subscription::Entity { client, id } => {
                if let Some(client) = client.upgrade() {
                    let mut state = client.handler_set.lock();
                    let _ = state.entities_by_type_and_remote_id.remove(id);
                }
            }
            Subscription::Message { client, id } => {
                if let Some(client) = client.upgrade() {
                    let mut state = client.handler_set.lock();
                    let _ = state.entity_types_by_message_type.remove(id);
                    let _ = state.message_handlers.remove(id);
                }
            }
        }
    }
}

pub struct PendingEntitySubscription<T: 'static> {
    client: Arc<Client>,
    remote_id: u64,
    _entity_type: PhantomData<T>,
    consumed: bool,
}

impl<T: 'static> PendingEntitySubscription<T> {
    pub fn set_entity(mut self, entity: &Entity<T>, cx: &AsyncApp) -> Subscription {
        self.consumed = true;
        let mut handlers = self.client.handler_set.lock();
        let id = (TypeId::of::<T>(), self.remote_id);
        let Some(EntityMessageSubscriber::Pending(messages)) =
            handlers.entities_by_type_and_remote_id.remove(&id)
        else {
            unreachable!()
        };

        handlers.entities_by_type_and_remote_id.insert(
            id,
            EntityMessageSubscriber::Entity {
                handle: entity.downgrade().into(),
            },
        );
        drop(handlers);
        for message in messages {
            let client_id = self.client.id();
            let type_name = message.payload_type_name();
            let sender_id = message.original_sender_id();
            log::debug!(
                "handling queued rpc message. client_id:{}, sender_id:{:?}, type:{}",
                client_id,
                sender_id,
                type_name
            );
            self.client.handle_message(message, cx);
        }
        Subscription::Entity {
            client: Arc::downgrade(&self.client),
            id,
        }
    }
}

impl<T: 'static> Drop for PendingEntitySubscription<T> {
    fn drop(&mut self) {
        if !self.consumed {
            let mut state = self.client.handler_set.lock();
            if let Some(EntityMessageSubscriber::Pending(messages)) = state
                .entities_by_type_and_remote_id
                .remove(&(TypeId::of::<T>(), self.remote_id))
            {
                for message in messages {
                    log::info!("unhandled message {}", message.payload_type_name());
                }
            }
        }
    }
}

#[derive(Copy, Clone, Deserialize, Debug, RegisterSetting)]
pub struct TelemetrySettings {
    pub diagnostics: bool,
    pub metrics: bool,
    pub anthropic_retention: bool,
}

impl settings::Settings for TelemetrySettings {
    fn from_settings(content: &SettingsContent) -> Self {
        let telemetry = content.telemetry.as_ref().unwrap();
        Self {
            diagnostics: telemetry.diagnostics.unwrap(),
            metrics: telemetry.metrics.unwrap(),
            anthropic_retention: telemetry.anthropic_retention.unwrap(),
        }
    }
}

impl Client {
    pub fn new(
        clock: Arc<dyn SystemClock>,
        http: Arc<HttpClientWithUrl>,
        cx: &mut App,
    ) -> Arc<Self> {
        Self::new_with_session(clock, http, None, cx)
    }

    fn new_with_session(
        clock: Arc<dyn SystemClock>,
        http: Arc<HttpClientWithUrl>,
        zed_session: Option<ClientCredentialsProvider>,
        cx: &mut App,
    ) -> Arc<Self> {
        let desktop = zed_session.is_some();
        let collaboration_enabled = !desktop || CollaborationSettings::get_global(cx).enabled;
        let client = Arc::new(Self {
            id: AtomicU64::new(0),
            peer: Peer::new(0),
            telemetry: Telemetry::new(clock, http.clone(), cx),
            cloud_client: Arc::new(CloudApiClient::new(http.clone())),
            http,
            credentials_provider: zed_credentials_provider::global(cx),
            zed_session,
            session_generation: AtomicU64::new(0),
            state: RwLock::new(ClientState {
                collaboration: collaboration_enabled.then(barrier::channel),
                ..ClientState::default()
            }),
            handler_set: Default::default(),
            message_to_client_handlers: Mutex::new(Vec::new()),
            sign_out_tx: Mutex::new(None),

            #[cfg(any(test, feature = "test-support"))]
            authenticate: Default::default(),
            #[cfg(any(test, feature = "test-support"))]
            establish_connection: Default::default(),
            #[cfg(any(test, feature = "test-support"))]
            rpc_url: RwLock::default(),
        });
        if desktop {
            let client = Arc::downgrade(&client);
            cx.observe_global::<settings::SettingsStore>(move |cx| {
                if let Some(client) = client.upgrade() {
                    client.set_collaboration_enabled(CollaborationSettings::get_global(cx).enabled);
                }
            })
            .detach();
        }
        client
    }

    pub fn collaboration_enabled(&self) -> bool {
        self.state.read().collaboration.is_some()
    }

    pub fn collaboration_generation(&self) -> u64 {
        self.state.read().collaboration_generation
    }

    fn collaboration_cancellation(&self) -> Option<barrier::Receiver> {
        self.state
            .read()
            .collaboration
            .as_ref()
            .map(|(_, receiver)| receiver.clone())
    }

    fn set_collaboration_enabled(&self, enabled: bool) {
        let mut state = self.state.write();
        if enabled == state.collaboration.is_some() {
            return;
        }
        state.collaboration = enabled.then(barrier::channel);
        if enabled {
            return;
        }

        state.collaboration_generation += 1;
        state._reconnect_task.take();
        self.peer.teardown();
        if matches!(
            *state.status.1.borrow(),
            Status::Connected { .. }
                | Status::Connecting
                | Status::ConnectionLost
                | Status::ConnectionError
                | Status::Reconnecting
                | Status::ReconnectionError { .. }
        ) {
            *state.status.0.borrow_mut() = if state.credentials.is_some() {
                Status::Authenticated
            } else {
                Status::SignedOut
            };
        }
    }

    pub fn production(cx: &mut App) -> Arc<Self> {
        Self::production_with_session(None, cx)
    }

    /// Only the desktop app may opt into restoring a user's Zed login.
    pub fn desktop(cx: &mut App) -> Arc<Self> {
        Self::production_with_session(Some(ClientCredentialsProvider::new(cx)), cx)
    }

    fn production_with_session(
        session: Option<ClientCredentialsProvider>,
        cx: &mut App,
    ) -> Arc<Self> {
        let clock = Arc::new(clock::RealSystemClock);
        let http = Arc::new(HttpClientWithUrl::new_url(
            cx.http_client(),
            &ClientSettings::get_global(cx).server_url,
            cx.http_client().proxy().cloned(),
        ));
        Self::new_with_session(clock, http, session, cx)
    }

    pub fn id(&self) -> u64 {
        self.id.load(Ordering::SeqCst)
    }

    pub fn http_client(&self) -> Arc<HttpClientWithUrl> {
        self.http.clone()
    }

    pub fn credentials_provider(&self) -> Arc<dyn CredentialsProvider> {
        self.credentials_provider.clone()
    }

    pub fn cloud_client(&self) -> Arc<CloudApiClient> {
        self.cloud_client.clone()
    }

    pub fn set_id(&self, id: u64) -> &Self {
        self.id.store(id, Ordering::SeqCst);
        self
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn teardown(&self) {
        let mut state = self.state.write();
        state._reconnect_task.take();
        state._cloud_connection_task.take();
        self.handler_set.lock().clear();
        self.peer.teardown();
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn override_authenticate<F>(&self, authenticate: F) -> &Self
    where
        F: 'static + Send + Sync + Fn(&AsyncApp) -> Task<Result<Credentials>>,
    {
        *self.authenticate.write() = Some(Box::new(authenticate));
        self
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn override_establish_connection<F>(&self, connect: F) -> &Self
    where
        F: 'static
            + Send
            + Sync
            + Fn(&Credentials, &AsyncApp) -> Task<Result<Connection, EstablishConnectionError>>,
    {
        *self.establish_connection.write() = Some(Box::new(connect));
        self
    }

    pub fn global(cx: &App) -> Arc<Self> {
        cx.global::<GlobalClient>().0.clone()
    }
    pub fn set_global(client: Arc<Client>, cx: &mut App) {
        cx.set_global(GlobalClient(client))
    }

    pub fn user_id(&self) -> Option<u64> {
        self.state
            .read()
            .credentials
            .as_ref()
            .map(|credentials| credentials.user_id)
    }

    pub fn peer_id(&self) -> Option<PeerId> {
        if let Status::Connected { peer_id, .. } = &*self.status().borrow() {
            Some(*peer_id)
        } else {
            None
        }
    }

    pub fn status(&self) -> watch::Receiver<Status> {
        self.state.read().status.1.clone()
    }

    /// Watches successful cloud websocket reconnections.
    ///
    /// The value is bumped each time the websocket handshake completes. The
    /// initial `0` means no reconnection yet.
    pub fn cloud_connection_id(&self) -> watch::Receiver<u64> {
        self.state.read().cloud_connection_id.1.clone()
    }

    fn set_status(self: &Arc<Self>, status: Status, cx: &AsyncApp) {
        log::info!("set status on client {}: {:?}", self.id(), status);
        let mut state = self.state.write();
        *state.status.0.borrow_mut() = status;

        match status {
            Status::Connected { .. } => {
                state._reconnect_task = None;
            }
            Status::ConnectionLost => {
                let client = self.clone();
                state._reconnect_task = Some(cx.spawn(async move |cx| {
                    #[cfg(any(test, feature = "test-support"))]
                    let mut rng = StdRng::seed_from_u64(0);
                    #[cfg(not(any(test, feature = "test-support")))]
                    let mut rng = StdRng::from_os_rng();

                    let mut delay = INITIAL_RECONNECTION_DELAY;
                    loop {
                        match client.connect(true, cx).await {
                            ConnectionResult::Timeout => {
                                log::error!("client connect attempt timed out")
                            }
                            ConnectionResult::ConnectionReset => {
                                log::error!("client connect attempt reset")
                            }
                            ConnectionResult::Result(r) => {
                                if let Err(error) = r {
                                    log::error!("failed to connect: {error}");
                                } else {
                                    break;
                                }
                            }
                        }

                        if matches!(
                            *client.status().borrow(),
                            Status::AuthenticationError | Status::ConnectionError
                        ) {
                            client.set_status(
                                Status::ReconnectionError {
                                    next_reconnection: Instant::now() + delay,
                                },
                                cx,
                            );
                            let jitter = Duration::from_millis(
                                rng.random_range(0..delay.as_millis() as u64),
                            );
                            cx.background_executor().timer(delay + jitter).await;
                            delay = cmp::min(delay * 2, MAX_RECONNECTION_DELAY);
                        } else {
                            break;
                        }
                    }
                }));
            }
            Status::SignedOut | Status::UpgradeRequired => {
                self.telemetry.set_authenticated_user_info(None, false);
                state._reconnect_task.take();
                state._cloud_connection_task.take();
            }
            _ => {}
        }
    }

    pub fn subscribe_to_entity<T>(
        self: &Arc<Self>,
        remote_id: u64,
    ) -> Result<PendingEntitySubscription<T>>
    where
        T: 'static,
    {
        let id = (TypeId::of::<T>(), remote_id);

        let mut state = self.handler_set.lock();
        anyhow::ensure!(
            !state.entities_by_type_and_remote_id.contains_key(&id),
            "already subscribed to entity"
        );

        state
            .entities_by_type_and_remote_id
            .insert(id, EntityMessageSubscriber::Pending(Default::default()));

        Ok(PendingEntitySubscription {
            client: self.clone(),
            remote_id,
            consumed: false,
            _entity_type: PhantomData,
        })
    }

    #[track_caller]
    pub fn add_message_handler<M, E, H, F>(
        self: &Arc<Self>,
        entity: WeakEntity<E>,
        handler: H,
    ) -> Subscription
    where
        M: EnvelopedMessage,
        E: 'static,
        H: 'static + Sync + Fn(Entity<E>, TypedEnvelope<M>, AsyncApp) -> F + Send + Sync,
        F: 'static + Future<Output = Result<()>>,
    {
        self.add_message_handler_impl(entity, move |entity, message, _, cx| {
            handler(entity, message, cx)
        })
    }

    fn add_message_handler_impl<M, E, H, F>(
        self: &Arc<Self>,
        entity: WeakEntity<E>,
        handler: H,
    ) -> Subscription
    where
        M: EnvelopedMessage,
        E: 'static,
        H: 'static
            + Sync
            + Fn(Entity<E>, TypedEnvelope<M>, AnyProtoClient, AsyncApp) -> F
            + Send
            + Sync,
        F: 'static + Future<Output = Result<()>>,
    {
        let message_type_id = TypeId::of::<M>();
        let mut state = self.handler_set.lock();
        state
            .entities_by_message_type
            .insert(message_type_id, entity.into());

        let prev_handler = state.message_handlers.insert(
            message_type_id,
            Arc::new(move |subscriber, envelope, client, cx| {
                let subscriber = subscriber.downcast::<E>().unwrap();
                let envelope = envelope.into_any().downcast::<TypedEnvelope<M>>().unwrap();
                handler(subscriber, *envelope, client, cx).boxed_local()
            }),
        );
        if prev_handler.is_some() {
            let location = std::panic::Location::caller();
            panic!(
                "{}:{} registered handler for the same message {} twice",
                location.file(),
                location.line(),
                std::any::type_name::<M>()
            );
        }

        Subscription::Message {
            client: Arc::downgrade(self),
            id: message_type_id,
        }
    }

    pub fn add_request_handler<M, E, H, F>(
        self: &Arc<Self>,
        entity: WeakEntity<E>,
        handler: H,
    ) -> Subscription
    where
        M: RequestMessage,
        E: 'static,
        H: 'static + Sync + Fn(Entity<E>, TypedEnvelope<M>, AsyncApp) -> F + Send + Sync,
        F: 'static + Future<Output = Result<M::Response>>,
    {
        self.add_message_handler_impl(entity, move |handle, envelope, this, cx| {
            Self::respond_to_request(envelope.receipt(), handler(handle, envelope, cx), this)
        })
    }

    async fn respond_to_request<T: RequestMessage, F: Future<Output = Result<T::Response>>>(
        receipt: Receipt<T>,
        response: F,
        client: AnyProtoClient,
    ) -> Result<()> {
        match response.await {
            Ok(response) => {
                client.send_response(receipt.message_id, response)?;
                Ok(())
            }
            Err(error) => {
                client.send_response(receipt.message_id, error.to_proto())?;
                Err(error)
            }
        }
    }

    fn check_session(&self, generation: u64) -> Result<()> {
        anyhow::ensure!(
            generation == self.session_generation.load(Ordering::SeqCst),
            "sign-in canceled"
        );
        Ok(())
    }

    pub async fn has_credentials(&self, cx: &AsyncApp) -> bool {
        if let Some(session) = &self.zed_session {
            return session
                .read_credentials(cx)
                .await
                .log_err()
                .flatten()
                .is_some();
        }
        false
    }

    pub async fn restore_session(self: &Arc<Self>, cx: &AsyncApp) -> Result<()> {
        if self.user_id().is_some() || !self.status().borrow().is_signed_out() {
            return Ok(());
        }
        let cancellation = self.collaboration_cancellation();
        if let Some(credentials) = self.existing_credentials(cx).await? {
            self.activate_session(&credentials, false, cx);
            self.start_cloud_session(credentials, cancellation, cx);
        }
        Ok(())
    }

    async fn existing_credentials(self: &Arc<Self>, cx: &AsyncApp) -> Result<Option<Credentials>> {
        let generation = self.session_generation.load(Ordering::SeqCst);
        let current = self.state.read().credentials.clone();
        let credentials = if let Some(credentials) = current {
            credentials
        } else if let Some(session) = &self.zed_session
            && let Some(credentials) = session.read_credentials(cx).await?
        {
            credentials
        } else {
            return Ok(None);
        };
        self.check_session(generation)?;
        let validation = self
            .cloud_client
            .validate_credentials(credentials.user_id as u32, &credentials.access_token)
            .await;
        self.check_session(generation)?;
        match validation {
            Ok(true) => Ok(Some(credentials)),
            Ok(false) => {
                // Disconnecting cancels the reconnect task that may be running this check.
                // Revoke persistent access before that can happen.
                if let Some(session) = &self.zed_session {
                    let removed = session.delete_credentials(cx).await;
                    self.check_session(generation)?;
                    self.clear_session(cx);
                    removed?;
                }
                Ok(None)
            }
            Err(error) => {
                self.set_status(Status::AuthenticationError, cx);
                Err(error.context("failed to validate credentials"))
            }
        }
    }

    pub async fn sign_in(
        self: &Arc<Self>,
        try_provider: bool,
        cx: &AsyncApp,
    ) -> Result<Credentials> {
        let is_reauthenticating = !self.status().borrow().is_signed_out();
        if (self.user_id().is_some() || try_provider)
            && let Some(credentials) = self.existing_credentials(cx).await?
        {
            self.activate_session(&credentials, is_reauthenticating, cx);
            return Ok(credentials);
        }

        let generation = self.session_generation.fetch_add(1, Ordering::SeqCst) + 1;
        self.set_status(
            if is_reauthenticating {
                Status::Reauthenticating
            } else {
                Status::Authenticating
            },
            cx,
        );
        let mut status = self.status();
        let _ = status.next().await;
        let result = futures::select_biased! {
            result = self.authenticate(cx).fuse() => result,
            _ = status.next().fuse() => return Err(anyhow!("authentication canceled")),
        };
        self.check_session(generation)?;
        let credentials = match result {
            Ok(credentials) => credentials,
            Err(error) => {
                self.set_status(Status::AuthenticationError, cx);
                return Err(error);
            }
        };
        if IMPERSONATE_LOGIN.is_none()
            && let Some(session) = &self.zed_session
        {
            let result = session.write_credentials(&credentials, cx).await;
            self.check_session(generation)?;
            if let Err(error) = result {
                self.set_status(Status::AuthenticationError, cx);
                return Err(error.context("could not save Luma's Zed session"));
            }
        }
        self.activate_session(&credentials, is_reauthenticating, cx);
        Ok(credentials)
    }

    fn activate_session(
        self: &Arc<Self>,
        credentials: &Credentials,
        is_reauthenticating: bool,
        cx: &AsyncApp,
    ) {
        self.set_id(credentials.user_id);
        self.cloud_client
            .set_credentials(credentials.user_id as u32, credentials.access_token.clone());
        self.state.write().credentials = Some(credentials.clone());
        self.set_status(
            if is_reauthenticating {
                Status::Reauthenticated
            } else {
                Status::Authenticated
            },
            cx,
        );
    }

    /// Maintains a WebSocket connection with Cloud for receiving updates from the server.
    ///
    /// The connection is re-established with exponential backoff if it drops or fails to
    /// establish.
    fn connect_to_cloud(self: &Arc<Self>, cx: &AsyncApp) {
        let this = self.clone();
        let task = cx.spawn(async move |cx| {
            #[cfg(any(test, feature = "test-support"))]
            let mut rng = StdRng::seed_from_u64(0);
            #[cfg(not(any(test, feature = "test-support")))]
            let mut rng = StdRng::from_os_rng();

            let mut delay = INITIAL_RECONNECTION_DELAY;
            loop {
                match Self::run_cloud_connection(&this, cx).await {
                    Ok(()) => {
                        log::info!("cloud websocket disconnected, will reconnect");
                        delay = INITIAL_RECONNECTION_DELAY;
                    }
                    Err(err) => {
                        log::warn!(
                            "cloud websocket connect failed: {err:#}; retrying in {delay:?}"
                        );
                    }
                }

                let jitter = Duration::from_millis(rng.random_range(0..delay.as_millis() as u64));
                cx.background_executor().timer(delay + jitter).await;
                delay = cmp::min(delay * 2, MAX_RECONNECTION_DELAY);
            }
        });
        self.state.write()._cloud_connection_task = Some(task);
    }

    /// Runs a single attempt of the cloud websocket connection, returning once the connection
    /// closes (cleanly or otherwise) or fails to establish.
    async fn run_cloud_connection(self: &Arc<Self>, cx: &mut AsyncApp) -> Result<()> {
        let connect_task = cx.update({
            let cloud_client = self.cloud_client.clone();
            move |cx| cloud_client.connect(cx)
        })?;
        let connection = connect_task.await?;

        let (mut messages, _cloud_io_task) = cx.update(|cx| connection.spawn(cx));

        {
            let mut state = self.state.write();
            let mut cloud_connection_id = state.cloud_connection_id.0.borrow_mut();
            *cloud_connection_id = cloud_connection_id.saturating_add(1);
        }

        while let Some(message) = messages.next().await {
            if let Some(message) = message.log_err() {
                self.handle_message_to_client(message, cx);
            }
        }

        Ok(())
    }

    /// Performs a sign-in and also (optionally) connects to Collab.
    ///
    /// Only Zed staff automatically connect to Collab.
    pub async fn sign_in_with_optional_connect(
        self: &Arc<Self>,
        try_provider: bool,
        cx: &AsyncApp,
    ) -> Result<()> {
        // Don't try to sign in again if we're already connected to Collab, as it will temporarily disconnect us.
        if self.status().borrow().is_connected() {
            return Ok(());
        }

        let cancellation = self.collaboration_cancellation();
        let credentials = self.sign_in(try_provider, cx).await?;
        self.start_cloud_session(credentials, cancellation, cx);
        Ok(())
    }

    fn start_cloud_session(
        self: &Arc<Self>,
        credentials: Credentials,
        cancellation: Option<barrier::Receiver>,
        cx: &AsyncApp,
    ) {
        self.connect_to_cloud(cx);
        let Some(mut cancellation) = cancellation else {
            return;
        };
        let generation = self.session_generation.load(Ordering::SeqCst);
        let (is_staff_tx, is_staff_rx) = oneshot::channel::<bool>();
        let mut is_staff_tx = Some(is_staff_tx);
        cx.update(|cx| {
            let subscription = cx.on_flags_ready(move |state, _cx| {
                if let Some(is_staff_tx) = is_staff_tx.take() {
                    is_staff_tx.send(state.is_staff).log_err();
                }
            });
            cx.spawn({
                let client = self.clone();
                async move |cx| {
                    let is_staff = futures::select_biased! {
                        _ = cancellation.next().fuse() => return Ok(()),
                        staff = is_staff_rx.fuse() => staff?,
                    };
                    drop(subscription);
                    if !is_staff
                        || client.check_session(generation).is_err()
                        || !matches!(
                            *client.status().borrow(),
                            Status::Authenticated | Status::Reauthenticated
                        )
                    {
                        return Ok(());
                    }
                    client.set_status(Status::Connecting, cx);
                    futures::select_biased! {
                        _ = cancellation.next().fuse() => Ok(()),
                        result = client.connect_with_credentials(credentials, cx).fuse() => {
                            result.into_response().context("client auth and connect")
                        },
                    }
                }
            })
            .detach_and_log_err(cx);
        });
    }

    pub async fn connect(
        self: &Arc<Self>,
        try_provider: bool,
        cx: &AsyncApp,
    ) -> ConnectionResult<()> {
        let Some(mut cancellation) = self.collaboration_cancellation() else {
            return ConnectionResult::Result(Err(anyhow!("Team collaboration is disabled")));
        };
        let was_disconnected = match *self.status().borrow() {
            Status::SignedOut | Status::Authenticated => true,
            Status::ConnectionError
            | Status::ConnectionLost
            | Status::Authenticating
            | Status::AuthenticationError
            | Status::Reauthenticating
            | Status::Reauthenticated
            | Status::ReconnectionError { .. } => false,
            Status::Connected { .. } | Status::Connecting | Status::Reconnecting => {
                return ConnectionResult::Result(Ok(()));
            }
            Status::UpgradeRequired => {
                return ConnectionResult::Result(
                    Err(EstablishConnectionError::UpgradeRequired)
                        .context("client auth and connect"),
                );
            }
        };
        let credentials = if try_provider && self.zed_session.is_some() {
            if self.status().borrow().is_signing_in() {
                return ConnectionResult::Result(Err(anyhow!("Zed sign-in already in progress")));
            }
            let existing = futures::select_biased! {
                _ = cancellation.next().fuse() => return ConnectionResult::ConnectionReset,
                credentials = self.existing_credentials(cx).fuse() => credentials,
            };
            match existing {
                Ok(Some(credentials)) => {
                    if matches!(
                        *self.status().borrow(),
                        Status::Connected { .. } | Status::Connecting | Status::Reconnecting
                    ) {
                        return ConnectionResult::Result(Ok(()));
                    }
                    if self.user_id().is_none() {
                        self.activate_session(&credentials, false, cx);
                        self.connect_to_cloud(cx);
                    }
                    credentials
                }
                Ok(None) => {
                    return ConnectionResult::Result(Err(anyhow!(
                        "Sign in to Zed in Settings → AI first"
                    )));
                }
                Err(error) => return ConnectionResult::Result(Err(error)),
            }
        } else {
            match self.sign_in(try_provider, cx).await {
                Ok(credentials) => credentials,
                Err(err) => return ConnectionResult::Result(Err(err)),
            }
        };

        futures::select_biased! {
            _ = cancellation.next().fuse() => ConnectionResult::ConnectionReset,
            result = async {
                if was_disconnected {
                    self.set_status(Status::Connecting, cx);
                } else {
                    self.set_status(Status::Reconnecting, cx);
                }
                self.connect_with_credentials(credentials, cx).await
            }.fuse() => result,
        }
    }

    async fn connect_with_credentials(
        self: &Arc<Self>,
        credentials: Credentials,
        cx: &AsyncApp,
    ) -> ConnectionResult<()> {
        let generation = self.session_generation.load(Ordering::SeqCst);
        let mut timeout =
            futures::FutureExt::fuse(cx.background_executor().timer(CONNECTION_TIMEOUT));
        futures::select_biased! {
            connection = self.establish_connection(&credentials, cx).fuse() => {
                if let Err(error) = self.check_session(generation) {
                    return ConnectionResult::Result(Err(error));
                }
                match connection {
                    Ok(conn) => {
                        futures::select_biased! {
                            result = self.set_connection(conn, generation, cx).fuse() => {
                                if let Err(error) = self.check_session(generation) {
                                    return ConnectionResult::Result(Err(error));
                                }
                                match result.context("client auth and connect") {
                                    Ok(()) => ConnectionResult::Result(Ok(())),
                                    Err(err) => {
                                        self.set_status(Status::ConnectionError, cx);
                                        ConnectionResult::Result(Err(err))
                                    },
                                }
                            },
                            _ = timeout => {
                                if self.check_session(generation).is_ok() {
                                    self.set_status(Status::ConnectionError, cx);
                                }
                                ConnectionResult::Timeout
                            }
                        }
                    }
                    Err(EstablishConnectionError::Unauthorized) => {
                        self.set_status(Status::ConnectionError, cx);
                        ConnectionResult::Result(Err(EstablishConnectionError::Unauthorized).context("client auth and connect"))
                    }
                    Err(EstablishConnectionError::UpgradeRequired) => {
                        self.set_status(Status::UpgradeRequired, cx);
                        ConnectionResult::Result(Err(EstablishConnectionError::UpgradeRequired).context("client auth and connect"))
                    }
                    Err(error) => {
                        self.set_status(Status::ConnectionError, cx);
                        ConnectionResult::Result(Err(error).context("client auth and connect"))
                    }
                }
            }
            _ = &mut timeout => {
                if self.check_session(generation).is_ok() {
                    self.set_status(Status::ConnectionError, cx);
                }
                ConnectionResult::Timeout
            }
        }
    }

    async fn set_connection(
        self: &Arc<Self>,
        conn: Connection,
        generation: u64,
        cx: &AsyncApp,
    ) -> Result<()> {
        let executor = cx.background_executor();
        log::debug!("add connection to peer");
        let (connection_id, handle_io, mut incoming) = self.peer.add_connection(conn, {
            let executor = executor.clone();
            move |duration| executor.timer(duration)
        });
        let handle_io = executor.spawn(handle_io);

        let peer_id = async {
            log::debug!("waiting for server hello");
            let message = incoming.next().await.context("no hello message received")?;
            log::debug!("got server hello");
            let hello_message_type_name = message.payload_type_name().to_string();
            let hello = message
                .into_any()
                .downcast::<TypedEnvelope<proto::Hello>>()
                .map_err(|_| {
                    anyhow!(
                        "invalid hello message received: {:?}",
                        hello_message_type_name
                    )
                })?;
            let peer_id = hello.payload.peer_id.context("invalid peer id")?;
            Ok(peer_id)
        };

        let peer_id = match peer_id.await.and_then(|peer_id| {
            self.check_session(generation)?;
            Ok(peer_id)
        }) {
            Ok(peer_id) => peer_id,
            Err(error) => {
                self.peer.disconnect(connection_id);
                return Err(error);
            }
        };

        log::debug!(
            "set status to connected (connection id: {:?}, peer id: {:?})",
            connection_id,
            peer_id
        );
        self.set_status(
            Status::Connected {
                peer_id,
                connection_id,
            },
            cx,
        );

        cx.spawn({
            let this = self.clone();
            async move |cx| {
                while let Some(message) = incoming.next().await {
                    this.handle_message(message, cx);
                    // Don't starve the main thread when receiving lots of messages at once.
                    smol::future::yield_now().await;
                }
            }
        })
        .detach();

        cx.spawn({
            let this = self.clone();
            async move |cx| match handle_io.await {
                Ok(()) => {
                    if *this.status().borrow()
                        == (Status::Connected {
                            connection_id,
                            peer_id,
                        })
                    {
                        this.set_status(Status::SignedOut, cx);
                    }
                }
                Err(err) => {
                    if this.connection_id().ok() == Some(connection_id) {
                        log::error!("connection error: {:?}", err);
                        this.set_status(Status::ConnectionLost, cx);
                    }
                }
            }
        })
        .detach();

        Ok(())
    }

    fn authenticate(self: &Arc<Self>, cx: &AsyncApp) -> Task<Result<Credentials>> {
        #[cfg(any(test, feature = "test-support"))]
        if let Some(callback) = self.authenticate.read().as_ref() {
            return callback(cx);
        }

        self.authenticate_with_browser(cx)
    }

    fn establish_connection(
        self: &Arc<Self>,
        credentials: &Credentials,
        cx: &AsyncApp,
    ) -> Task<Result<Connection, EstablishConnectionError>> {
        #[cfg(any(test, feature = "test-support"))]
        if let Some(callback) = self.establish_connection.read().as_ref() {
            return callback(credentials, cx);
        }

        self.establish_websocket_connection(credentials, cx)
    }

    fn rpc_url(
        &self,
        http: Arc<HttpClientWithUrl>,
        release_channel: Option<ReleaseChannel>,
    ) -> impl Future<Output = Result<url::Url>> + use<> {
        #[cfg(any(test, feature = "test-support"))]
        let url_override = self.rpc_url.read().clone();

        async move {
            #[cfg(any(test, feature = "test-support"))]
            if let Some(url) = url_override {
                return Ok(url);
            }

            if let Some(url) = &*ZED_RPC_URL {
                return Url::parse(url).context("invalid rpc url");
            }

            let mut url = http.build_url("/rpc");
            if let Some(preview_param) =
                release_channel.and_then(|channel| channel.release_query_param())
            {
                url += "?";
                url += preview_param;
            }

            let response = http.get(&url, Default::default(), false).await?;
            anyhow::ensure!(
                response.status().is_redirection(),
                "unexpected /rpc response status {}",
                response.status()
            );
            let collab_url = response
                .headers()
                .get("Location")
                .context("missing location header in /rpc response")?
                .to_str()
                .map_err(EstablishConnectionError::other)?
                .to_string();
            Url::parse(&collab_url).with_context(|| format!("parsing collab rpc url {collab_url}"))
        }
    }

    fn establish_websocket_connection(
        self: &Arc<Self>,
        credentials: &Credentials,
        cx: &AsyncApp,
    ) -> Task<Result<Connection, EstablishConnectionError>> {
        let release_channel = cx.update(|cx| ReleaseChannel::try_global(cx));
        let app_version = cx.update(|cx| AppVersion::global(cx).to_string());

        let http = self.http.clone();
        let proxy = http.proxy().cloned();
        let user_agent = http.user_agent().cloned();
        let credentials = credentials.clone();
        let rpc_url = self.rpc_url(http, release_channel);
        let system_id = self.telemetry.system_id();
        let metrics_id = self.telemetry.metrics_id();
        cx.spawn(async move |cx| {
            use HttpOrHttps::*;

            #[derive(Debug)]
            enum HttpOrHttps {
                Http,
                Https,
            }

            let mut rpc_url = rpc_url.await?;
            let url_scheme = match rpc_url.scheme() {
                "https" => Https,
                "http" => Http,
                _ => Err(anyhow!("invalid rpc url: {}", rpc_url))?,
            };

            let stream = gpui_tokio::Tokio::spawn_result(cx, {
                let rpc_url = rpc_url.clone();
                async move {
                    let rpc_host = rpc_url
                        .host_str()
                        .zip(rpc_url.port_or_known_default())
                        .context("missing host in rpc url")?;
                    Ok(match proxy {
                        Some(proxy) if !excluded_from_proxy(rpc_host.0) => {
                            connect_proxy_stream(&proxy, rpc_host).await?
                        }
                        _ => Box::new(TcpStream::connect(rpc_host).await?),
                    })
                }
            })
            .await?;

            log::info!("connected to rpc endpoint {}", rpc_url);

            rpc_url
                .set_scheme(match url_scheme {
                    Https => "wss",
                    Http => "ws",
                })
                .unwrap();

            // We call `into_client_request` to let `tungstenite` construct the WebSocket request
            // for us from the RPC URL.
            //
            // Among other things, it will generate and set a `Sec-WebSocket-Key` header for us.
            let mut request = IntoClientRequest::into_client_request(rpc_url.as_str())?;

            // We then modify the request to add our desired headers.
            let request_headers = request.headers_mut();
            request_headers.insert(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&credentials.authorization_header())?,
            );
            request_headers.insert(
                "x-zed-protocol-version",
                HeaderValue::from_str(&rpc::PROTOCOL_VERSION.to_string())?,
            );
            request_headers.insert("x-zed-app-version", HeaderValue::from_str(&app_version)?);
            request_headers.insert(
                "x-zed-release-channel",
                HeaderValue::from_str(release_channel.map(|r| r.dev_name()).unwrap_or("unknown"))?,
            );
            if let Some(user_agent) = user_agent {
                request_headers.insert(http::header::USER_AGENT, user_agent);
            }
            if let Some(system_id) = system_id {
                request_headers.insert("x-zed-system-id", HeaderValue::from_str(&system_id)?);
            }
            if let Some(metrics_id) = metrics_id {
                request_headers.insert("x-zed-metrics-id", HeaderValue::from_str(&metrics_id)?);
            }

            let (stream, _) = async_tungstenite::tokio::client_async_tls_with_connector_and_config(
                request,
                stream,
                Some(Arc::new(http_client_tls::tls_config()).into()),
                None,
            )
            .await?;

            Ok(Connection::new(
                stream
                    .map_err(|error| anyhow!(error))
                    .sink_map_err(|error| anyhow!(error)),
            ))
        })
    }

    pub fn authenticate_with_browser(self: &Arc<Self>, cx: &AsyncApp) -> Task<Result<Credentials>> {
        let http = self.http.clone();
        let this = self.clone();
        cx.spawn(async move |cx| {
            let background = cx.background_executor().clone();

            let (open_url_tx, open_url_rx) = oneshot::channel::<String>();
            cx.update(|cx| {
                cx.spawn(async move |cx| {
                    if let Ok(url) = open_url_rx.await {
                        cx.update(|cx| cx.open_url(&url));
                    }
                })
                .detach();
            });

            let credentials = background
                .clone()
                .spawn(async move {
                    // Generate a pair of asymmetric encryption keys. The public key will be used by the
                    // zed server to encrypt the user's access token, so that it can'be intercepted by
                    // any other app running on the user's device.
                    let (public_key, private_key) =
                        rpc::auth::keypair().context("failed to generate keypair for auth")?;
                    let public_key = String::try_from(public_key)
                        .context("failed to serialize public key for auth")?;

                    if let Some((login, token)) =
                        IMPERSONATE_LOGIN.as_ref().zip(ADMIN_API_TOKEN.as_ref())
                    {
                        if !*USE_WEB_LOGIN {
                            return this
                                .authenticate_as_admin(http, login.clone(), token.clone())
                                .await;
                        }
                    }

                    // Start an HTTP server to receive the redirect from Zed's sign-in page.
                    let server = tiny_http::Server::http("127.0.0.1:0")
                        .map_err(|e| anyhow!(e).context("failed to bind callback port"))?;
                    let port = server
                        .server_addr()
                        .to_ip()
                        .context("server not bound to a TCP address")?
                        .port();

                    #[derive(Serialize)]
                    struct NativeAppSignInQueryParams {
                        native_app_port: u16,
                        native_app_public_key: String,
                        system_id: Option<Arc<str>>,
                    }

                    // Open the Zed sign-in page in the user's browser, with query parameters that indicate
                    // that the user is signing in from a Zed app running on the same device.
                    let url = http.build_url(&format!(
                        "/native_app_signin?{}",
                        serde_urlencoded::to_string(&NativeAppSignInQueryParams {
                            native_app_port: port,
                            native_app_public_key: public_key,
                            system_id: this.telemetry.system_id(),
                        })?
                    ));

                    open_url_tx.send(url).log_err();

                    #[derive(Deserialize)]
                    struct CallbackParams {
                        pub user_id: String,
                        pub access_token: String,
                    }

                    // Receive the HTTP request from the user's browser. Retrieve the user id and encrypted
                    // access token from the query params.
                    //
                    // TODO - Avoid ever starting more than one HTTP server. Maybe switch to using a
                    // custom URL scheme instead of this local HTTP server.
                    let (user_id, access_token) = background
                        .spawn(async move {
                            for _ in 0..100 {
                                if let Some(req) = server.recv_timeout(Duration::from_secs(1))? {
                                    let path = req.url();
                                    let url = Url::parse(&format!("http://example.com{}", path))
                                        .context("failed to parse login notification url")?;
                                    let callback_params: CallbackParams =
                                        serde_urlencoded::from_str(url.query().unwrap_or_default())
                                            .context(
                                                "failed to parse sign-in callback query parameters",
                                            )?;

                                    let post_auth_url =
                                        http.build_url("/native_app_signin_succeeded");
                                    req.respond(
                                        tiny_http::Response::empty(302).with_header(
                                            tiny_http::Header::from_bytes(
                                                &b"Location"[..],
                                                post_auth_url.as_bytes(),
                                            )
                                            .unwrap(),
                                        ),
                                    )
                                    .context("failed to respond to login http request")?;
                                    return Ok((
                                        callback_params.user_id,
                                        callback_params.access_token,
                                    ));
                                }
                            }

                            anyhow::bail!("didn't receive login redirect");
                        })
                        .await?;

                    let access_token = private_key
                        .decrypt_string(&access_token)
                        .context("failed to decrypt access token")?;

                    Ok(Credentials {
                        user_id: user_id.parse()?,
                        access_token,
                    })
                })
                .await?;

            cx.update(|cx| cx.activate(true));
            Ok(credentials)
        })
    }

    async fn authenticate_as_admin(
        self: &Arc<Self>,
        http: Arc<HttpClientWithUrl>,
        login: String,
        api_token: String,
    ) -> Result<Credentials> {
        #[derive(Serialize)]
        struct ImpersonateUserBody {
            github_login: String,
        }

        #[derive(Deserialize)]
        struct ImpersonateUserResponse {
            user_id: u64,
            access_token: String,
        }

        let url = self
            .http
            .build_zed_cloud_url("/internal/users/impersonate")?;
        let request = Request::post(url.as_str())
            .header("Content-Type", "application/json")
            .header("Authorization", format!("Bearer {api_token}"))
            .body(
                serde_json::to_string(&ImpersonateUserBody {
                    github_login: login,
                })?
                .into(),
            )?;

        let mut response = http.send(request).await?;
        let mut body = String::new();
        response.body_mut().read_to_string(&mut body).await?;
        anyhow::ensure!(
            response.status().is_success(),
            "admin user request failed {} - {}",
            response.status().as_u16(),
            body,
        );
        let response: ImpersonateUserResponse = serde_json::from_str(&body)?;

        Ok(Credentials {
            user_id: response.user_id,
            access_token: response.access_token,
        })
    }

    pub async fn cached_llm_token(
        &self,
        llm_token: &LlmApiToken,
        organization_id: OrganizationId,
    ) -> Result<String, ClientApiError> {
        let generation = self.session_generation.load(Ordering::SeqCst);
        let system_id = self.telemetry().system_id().map(|x| x.to_string());
        let cloud_client = self.cloud_client();
        let result = llm_token
            .cached(&cloud_client, system_id, organization_id)
            .await;
        if let Err(ClientApiError::Unauthorized) = result {
            self.request_session_sign_out(generation);
        }
        result
    }

    /// Sends an authenticated request to the Zed LLM service, retrying once
    /// with a refreshed token if the server signals that the cached LLM
    /// token is expired or otherwise rejected. Returns the raw response so
    /// callers can inspect headers and stream the body.
    pub async fn authenticated_llm_request(
        &self,
        llm_token: &LlmApiToken,
        organization_id: OrganizationId,
        build_request: impl Fn(&str) -> Result<http_client::Request<http_client::AsyncBody>>,
    ) -> Result<http_client::Response<http_client::AsyncBody>> {
        let generation = self.session_generation.load(Ordering::SeqCst);
        let http_client = self.http_client();
        let token = self
            .cached_llm_token(llm_token, organization_id.clone())
            .await?;
        self.check_session(generation)?;
        let response = http_client.send(build_request(&token)?).await?;
        if !response.needs_llm_token_refresh()
            && response.status() != http_client::http::StatusCode::UNAUTHORIZED
        {
            return Ok(response);
        }
        log::info!("LLM token rejected; refreshing and retrying request");
        self.check_session(generation)?;
        let token = self.refresh_llm_token(llm_token, organization_id).await?;
        self.check_session(generation)?;
        http_client.send(build_request(&token)?).await
    }

    pub async fn refresh_llm_token(
        &self,
        llm_token: &LlmApiToken,
        organization_id: OrganizationId,
    ) -> Result<String, ClientApiError> {
        let generation = self.session_generation.load(Ordering::SeqCst);
        let system_id = self.telemetry().system_id().map(|x| x.to_string());
        let cloud_client = self.cloud_client();
        let result = llm_token
            .refresh(&cloud_client, system_id, organization_id)
            .await;
        if let Err(ClientApiError::Unauthorized) = result {
            self.request_session_sign_out(generation);
        }
        result
    }

    pub async fn clear_and_refresh_llm_token(
        &self,
        llm_token: &LlmApiToken,
        organization_id: OrganizationId,
    ) -> Result<String, ClientApiError> {
        let generation = self.session_generation.load(Ordering::SeqCst);
        let system_id = self.telemetry().system_id().map(|x| x.to_string());
        let cloud_client = self.cloud_client();
        let result = llm_token
            .clear_and_refresh(&cloud_client, system_id, organization_id)
            .await;
        if let Err(ClientApiError::Unauthorized) = result {
            self.request_session_sign_out(generation);
        }
        result
    }

    pub async fn sign_out(self: &Arc<Self>, cx: &AsyncApp) {
        self.sign_out_checked(cx).await.log_err();
    }

    fn clear_session(self: &Arc<Self>, cx: &AsyncApp) {
        self.session_generation.fetch_add(1, Ordering::SeqCst);
        self.state.write().credentials = None;
        self.cloud_client.clear_credentials();
        self.disconnect(cx);
    }

    pub async fn sign_out_checked(self: &Arc<Self>, cx: &AsyncApp) -> Result<()> {
        self.clear_session(cx);
        if let Some(session) = &self.zed_session {
            session.delete_credentials(cx).await?;
        }
        Ok(())
    }

    /// Requests a sign out to be performed asynchronously.
    pub fn request_sign_out(&self) {
        self.request_session_sign_out(self.session_generation.load(Ordering::SeqCst));
    }

    fn request_session_sign_out(&self, generation: u64) {
        if let Some(sign_out_tx) = self.sign_out_tx.lock().as_ref() {
            sign_out_tx.unbounded_send(generation).log_err();
        }
    }

    pub fn disconnect(self: &Arc<Self>, cx: &AsyncApp) {
        self.peer.teardown();
        self.set_status(Status::SignedOut, cx);
    }

    pub fn reconnect(self: &Arc<Self>, cx: &AsyncApp) {
        if !self.collaboration_enabled() {
            return;
        }
        self.peer.teardown();
        self.set_status(Status::ConnectionLost, cx);
    }

    fn connection_id(&self) -> Result<ConnectionId> {
        let state = self.state.read();
        anyhow::ensure!(
            state.collaboration.is_some(),
            "Team collaboration is disabled"
        );
        if let Status::Connected { connection_id, .. } = *state.status.1.borrow() {
            Ok(connection_id)
        } else {
            anyhow::bail!("not connected");
        }
    }

    pub fn send<T: EnvelopedMessage>(&self, message: T) -> Result<()> {
        log::debug!("rpc send. client_id:{}, name:{}", self.id(), T::NAME);
        self.peer.send(self.connection_id()?, message)
    }

    pub fn request<T: RequestMessage>(
        &self,
        request: T,
    ) -> impl Future<Output = Result<T::Response>> + use<T> {
        self.request_envelope(request)
            .map_ok(|envelope| envelope.payload)
    }

    pub fn request_stream<T: RequestMessage>(
        &self,
        request: T,
    ) -> impl Future<Output = Result<impl Stream<Item = Result<T::Response>>>> {
        let client_id = self.id.load(Ordering::SeqCst);
        log::debug!(
            "rpc request start. client_id:{}. name:{}",
            client_id,
            T::NAME
        );
        let response = self
            .connection_id()
            .map(|conn_id| self.peer.request_stream(conn_id, request));
        async move {
            let response = response?.await;
            log::debug!(
                "rpc request finish. client_id:{}. name:{}",
                client_id,
                T::NAME
            );
            response
        }
    }

    pub fn request_envelope<T: RequestMessage>(
        &self,
        request: T,
    ) -> impl Future<Output = Result<TypedEnvelope<T::Response>>> + use<T> {
        let client_id = self.id();
        log::debug!(
            "rpc request start. client_id:{}. name:{}",
            client_id,
            T::NAME
        );
        let response = self
            .connection_id()
            .map(|conn_id| self.peer.request_envelope(conn_id, request));
        async move {
            let response = response?.await;
            log::debug!(
                "rpc request finish. client_id:{}. name:{}",
                client_id,
                T::NAME
            );
            response
        }
    }

    pub fn request_dynamic(
        &self,
        envelope: proto::Envelope,
        request_type: &'static str,
    ) -> impl Future<Output = Result<proto::Envelope>> + use<> {
        let client_id = self.id();
        log::debug!(
            "rpc request start. client_id:{}. name:{}",
            client_id,
            request_type
        );
        let response = self
            .connection_id()
            .map(|conn_id| self.peer.request_dynamic(conn_id, envelope, request_type));
        async move {
            let response = response?.await;
            log::debug!(
                "rpc request finish. client_id:{}. name:{}",
                client_id,
                request_type
            );
            Ok(response?.0)
        }
    }

    fn handle_message(self: &Arc<Client>, message: Box<dyn AnyTypedEnvelope>, cx: &AsyncApp) {
        let sender_id = message.sender_id();
        if self.zed_session.is_some() && self.connection_id().ok() != Some(sender_id.into()) {
            return;
        }
        let request_id = message.message_id();
        let type_name = message.payload_type_name();
        let original_sender_id = message.original_sender_id();

        if let Some(future) = ProtoMessageHandlerSet::handle_message(
            &self.handler_set,
            message,
            self.clone().into(),
            cx.clone(),
        ) {
            let client_id = self.id();
            log::debug!(
                "rpc message received. client_id:{}, sender_id:{:?}, type:{}",
                client_id,
                original_sender_id,
                type_name
            );
            cx.spawn(async move |_| match future.await {
                Ok(()) => {
                    log::debug!("rpc message handled. client_id:{client_id}, sender_id:{original_sender_id:?}, type:{type_name}");
                }
                Err(error) => {
                    log::error!("error handling message. client_id:{client_id}, sender_id:{original_sender_id:?}, type:{type_name}, error:{error:#}");
                }
            })
            .detach();
        } else {
            log::info!("unhandled message {}", type_name);
            self.peer
                .respond_with_unhandled_message(sender_id.into(), request_id, type_name)
                .log_err();
        }
    }

    pub fn add_message_to_client_handler(
        self: &Arc<Client>,
        handler: impl Fn(&MessageToClient, &mut App) + Send + Sync + 'static,
    ) {
        self.message_to_client_handlers
            .lock()
            .push(Box::new(handler));
    }

    fn handle_message_to_client(self: &Arc<Client>, message: MessageToClient, cx: &AsyncApp) {
        cx.update(|cx| {
            for handler in self.message_to_client_handlers.lock().iter() {
                handler(&message, cx);
            }
        });
    }

    pub fn telemetry(&self) -> &Arc<Telemetry> {
        &self.telemetry
    }
}

impl ProtoClient for Client {
    fn request(
        &self,
        envelope: proto::Envelope,
        request_type: &'static str,
    ) -> BoxFuture<'static, Result<proto::Envelope>> {
        self.request_dynamic(envelope, request_type).boxed()
    }

    fn request_stream(
        &self,
        envelope: proto::Envelope,
        request_type: &'static str,
    ) -> BoxFuture<'static, Result<BoxStream<'static, Result<proto::Envelope>>>> {
        let client_id = self.id();
        let response = self.connection_id().map(|connection_id| {
            self.peer
                .request_stream_dynamic(connection_id, envelope, request_type)
        });

        async move {
            log::debug!(
                "rpc stream request start. client_id:{}. name:{}",
                client_id,
                request_type
            );
            let response = response?.await;
            log::debug!(
                "rpc stream request opened. client_id:{}. name:{}",
                client_id,
                request_type
            );
            response
        }
        .boxed()
    }

    fn send(&self, envelope: proto::Envelope, message_type: &'static str) -> Result<()> {
        log::debug!("rpc send. client_id:{}, name:{}", self.id(), message_type);
        let connection_id = self.connection_id()?;
        self.peer.send_dynamic(connection_id, envelope)
    }

    fn send_response(&self, envelope: proto::Envelope, message_type: &'static str) -> Result<()> {
        log::debug!(
            "rpc respond. client_id:{}, name:{}",
            self.id(),
            message_type
        );
        let connection_id = self.connection_id()?;
        self.peer.send_dynamic(connection_id, envelope)
    }

    fn message_handler_set(&self) -> &Mutex<ProtoMessageHandlerSet> {
        &self.handler_set
    }

    fn is_via_collab(&self) -> bool {
        true
    }

    fn has_wsl_interop(&self) -> bool {
        false
    }
}

/// Only register Luma's scheme with the OS. Existing Zed links remain valid inputs.
pub const LUMA_URL_SCHEME: &str = "luma";

pub fn desktop_link_path(link: &str) -> Option<&str> {
    let (scheme, path) = link.split_once("://")?;
    matches!(scheme, LUMA_URL_SCHEME | "zed").then_some(path)
}

/// A parsed Zed link that can be handled internally by the application.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ZedLink {
    /// Join a channel: `zed.dev/channel/channel-name-123` or `zed://channel/channel-name-123`
    Channel { channel_id: u64 },
    /// Open channel notes: `zed.dev/channel/channel-name-123/notes` or with heading `notes#heading`
    ChannelNotes {
        channel_id: u64,
        heading: Option<String>,
    },
}

/// Parses the given link into a Zed link.
///
/// Returns a [`Some`] containing the parsed link if the link is a recognized Zed link
/// that should be handled internally by the application.
/// Returns [`None`] for links that should be opened in the browser.
pub fn parse_zed_link(link: &str, cx: &App) -> Option<ZedLink> {
    let server_url = &ClientSettings::get_global(cx).server_url;
    let path = link
        .strip_prefix(server_url)
        .and_then(|result| result.strip_prefix('/'))
        .or_else(|| desktop_link_path(link))?;

    let mut parts = path.split('/');

    if parts.next() != Some("channel") {
        return None;
    }

    let slug = parts.next()?;
    let id_str = slug.split('-').next_back()?;
    let channel_id = id_str.parse::<u64>().ok()?;

    let Some(next) = parts.next() else {
        return Some(ZedLink::Channel { channel_id });
    };

    if let Some(heading) = next.strip_prefix("notes#") {
        return Some(ZedLink::ChannelNotes {
            channel_id,
            heading: Some(heading.to_string()),
        });
    }

    if next == "notes" {
        return Some(ZedLink::ChannelNotes {
            channel_id,
            heading: None,
        });
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test::{FakeServer, parse_authorization_header};

    use clock::FakeSystemClock;
    use gpui::{AppContext as _, BackgroundExecutor, TestAppContext};
    use http_client::FakeHttpClient;
    use parking_lot::Mutex;
    use proto::TypedEnvelope;
    use settings::SettingsStore;
    use std::future;

    #[derive(Default)]
    struct RecordingKeychain {
        calls: Mutex<Vec<(&'static str, String)>>,
        stored: Mutex<Option<(String, Vec<u8>)>>,
        deny: std::sync::atomic::AtomicBool,
    }

    impl CredentialsProvider for RecordingKeychain {
        fn read_credentials<'a>(
            &'a self,
            key: &'a str,
            _: &'a AsyncApp,
        ) -> futures::future::LocalBoxFuture<'a, Result<Option<(String, Vec<u8>)>>> {
            Box::pin(async move {
                self.calls.lock().push(("read", key.to_owned()));
                anyhow::ensure!(!self.deny.load(Ordering::SeqCst), "keychain unavailable");
                Ok(self.stored.lock().clone())
            })
        }

        fn write_credentials<'a>(
            &'a self,
            key: &'a str,
            username: &'a str,
            password: &'a [u8],
            _: &'a AsyncApp,
        ) -> futures::future::LocalBoxFuture<'a, Result<()>> {
            Box::pin(async move {
                self.calls.lock().push(("write", key.to_owned()));
                anyhow::ensure!(!self.deny.load(Ordering::SeqCst), "keychain unavailable");
                *self.stored.lock() = Some((username.to_owned(), password.to_vec()));
                Ok(())
            })
        }

        fn delete_credentials<'a>(
            &'a self,
            key: &'a str,
            _: &'a AsyncApp,
        ) -> futures::future::LocalBoxFuture<'a, Result<()>> {
            Box::pin(async move {
                self.calls.lock().push(("delete", key.to_owned()));
                anyhow::ensure!(!self.deny.load(Ordering::SeqCst), "keychain unavailable");
                *self.stored.lock() = None;
                Ok(())
            })
        }
    }

    fn session_client(keychain: &Arc<RecordingKeychain>, cx: &mut TestAppContext) -> Arc<Client> {
        cx.update(|cx| {
            let mut session = ClientCredentialsProvider::new(cx);
            session.provider = keychain.clone();
            let client = Client::new_with_session(
                Arc::new(FakeSystemClock::new()),
                FakeHttpClient::with_200_response(),
                Some(session),
                cx,
            );
            client.override_authenticate(|_| panic!("must not launch interactive login"));
            client
        })
    }

    #[gpui::test]
    async fn first_launch_does_not_probe_zed_credentials(cx: &mut TestAppContext) {
        init_test(cx);
        let keychain = Arc::new(RecordingKeychain::default());
        let client = session_client(&keychain, cx);
        assert!(!client.has_credentials(&cx.to_async()).await);
        client
            .restore_session(&cx.to_async())
            .await
            .expect("no session");
        assert!(
            client
                .connect(true, &cx.to_async())
                .await
                .into_response()
                .is_err()
        );
        client.sign_out(&cx.to_async()).await;
        assert!(
            keychain.calls.lock().is_empty(),
            "unexpected keychain access"
        );
    }

    fn allow_test_login(client: &Arc<Client>) {
        client.override_authenticate(|_| {
            Task::ready(Ok(Credentials {
                user_id: 42,
                access_token: "test".to_owned(),
            }))
        });
    }

    fn set_collaboration(cx: &mut TestAppContext, enabled: bool) {
        use gpui::UpdateGlobal as _;
        cx.update(|cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.enable_collaboration = Some(enabled);
                });
            });
        });
    }

    fn mock_cloud_connection(client: &Client, cx: &AsyncApp) {
        // The real Cloud websocket uses Tokio even when the HTTP client is a fake.
        client.state.write()._cloud_connection_task =
            Some(cx.spawn(async |_| future::pending().await));
    }

    #[gpui::test]
    async fn desktop_collaboration_is_opt_in_even_for_staff(cx: &mut TestAppContext) {
        init_test(cx);
        let client = session_client(&Arc::default(), cx);
        let context = cx.to_async();
        client.override_establish_connection(|_, _| panic!("unexpected collaboration attempt"));
        assert!(
            client
                .connect(false, &context)
                .await
                .into_response()
                .is_err()
        );
        client.reconnect(&context);
        assert_eq!(*client.status().borrow(), Status::SignedOut);
        allow_test_login(&client);
        client
            .sign_in_with_optional_connect(false, &context)
            .await
            .expect("Cloud login");
        mock_cloud_connection(&client, &context);
        cx.update(|cx| cx.update_flags(true, vec![]));
        cx.run_until_parked();
        assert_eq!(*client.status().borrow(), Status::Authenticated);
        assert!(client.state.read()._cloud_connection_task.is_some());
        client.teardown();
    }

    #[gpui::test]
    async fn desktop_collaboration_disconnect_preserves_login(cx: &mut TestAppContext) {
        init_test(cx);
        let keychain = Arc::new(RecordingKeychain::default());
        let client = session_client(&keychain, cx);
        let context = cx.to_async();
        set_collaboration(cx, true);
        let server = FakeServer::for_client(42, &client, cx).await;
        assert!(client.status().borrow().is_connected());
        mock_cloud_connection(&client, &context);
        let generation = client.collaboration_generation();
        set_collaboration(cx, false);
        cx.run_until_parked();
        assert_ne!(client.collaboration_generation(), generation);
        assert_eq!(*client.status().borrow(), Status::Authenticated);
        assert!(client.connection_id().is_err());
        assert!(
            client
                .connect(true, &context)
                .await
                .into_response()
                .is_err()
        );
        assert_eq!(client.user_id(), Some(42));
        assert!(client.cloud_client().has_credentials());
        assert!(client.state.read()._cloud_connection_task.is_some());
        assert!(client.has_credentials(&context).await);
        set_collaboration(cx, true);
        client
            .connect(true, &context)
            .await
            .into_response()
            .expect("connect again");
        assert!(client.status().borrow().is_connected());
        let mut status = client.status();
        server.forbid_connections();
        server.disconnect();
        while !matches!(status.next().await, Some(Status::ReconnectionError { .. })) {}
        set_collaboration(cx, false);
        set_collaboration(cx, true);
        server.allow_connections();
        cx.executor().advance_clock(Duration::from_secs(10));
        cx.run_until_parked();
        assert_eq!(*client.status().borrow(), Status::Authenticated);
        assert!(client.state.read()._reconnect_task.is_none());
        client.teardown();
    }

    #[gpui::test(iterations = 10)]
    async fn desktop_collaboration_does_not_resume_old_attempts(cx: &mut TestAppContext) {
        init_test(cx);
        let client = session_client(&Arc::default(), cx);
        allow_test_login(&client);
        set_collaboration(cx, true);
        let context = cx.to_async();
        client
            .sign_in_with_optional_connect(false, &context)
            .await
            .expect("Cloud login");
        mock_cloud_connection(&client, &context);
        let (started, waiting) = async_channel::bounded(1);
        client.override_establish_connection(move |_, cx| {
            started.try_send(()).expect("only one attempt");
            cx.spawn(async |_| future::pending().await)
        });
        let connecting = cx.spawn({
            let client = client.clone();
            move |cx| async move { client.connect(true, &cx).await }
        });
        waiting.recv().await.expect("attempt started");
        set_collaboration(cx, false);
        set_collaboration(cx, true);
        cx.update(|cx| cx.update_flags(true, vec![]));
        cx.run_until_parked();
        assert_eq!(*client.status().borrow(), Status::Authenticated);
        assert!(connecting.await.into_response().is_err());
        assert!(waiting.try_recv().is_err(), "stale staff auto-connect");
        client.teardown();
    }

    #[test]
    fn zed_key_is_bound_to_luma_data_directory_server_and_partition() {
        let store = |data: &str, server: &str, alias: Option<&str>| {
            ClientCredentialsProvider::for_settings(
                &ClientSettings {
                    server_url: server.into(),
                    credentials_url: alias.map(str::to_owned),
                },
                std::path::Path::new(data),
                Arc::new(RecordingKeychain::default()),
            )
        };
        let default = store("a", "https://zed.dev", None);
        assert!(default.key.starts_with("luma://zed-account/"));
        for other in [
            store("b", "https://zed.dev", None),
            store("a", "https://other.example", None),
            store("a", "https://zed.dev", Some("https://zed.dev")),
            store("a", "https://zed.dev", Some("luma://github.com/example")),
            store("a", "https://zed.dev", Some(&default.key)),
        ] {
            assert_ne!(other.key, default.key);
            assert_ne!(other.marker, default.marker);
            assert!(other.key.starts_with("luma://zed-account/"));
        }
    }

    #[gpui::test]
    async fn zed_login_restores_once_and_sign_out_revokes_only_luma(cx: &mut TestAppContext) {
        init_test(cx);
        let keychain = Arc::new(RecordingKeychain::default());
        let first = session_client(&keychain, cx);
        allow_test_login(&first);
        let context = cx.to_async();
        first
            .sign_in(false, &context)
            .await
            .expect("explicit sign-in");
        let session = first.zed_session.as_ref().expect("persistent client");
        let fs = cx.update(|cx| <dyn fs::Fs>::global(cx));
        assert_eq!(fs.load(&session.marker).await.expect("marker"), "1");
        let next = session_client(&keychain, cx);
        next.restore_session(&context).await.expect("restore");
        assert_eq!(next.user_id(), Some(42));
        assert!(next.cloud_client().has_credentials());
        next.sign_out_checked(&context).await.expect("sign out");
        assert!(next.user_id().is_none());
        assert!(!next.cloud_client().has_credentials());
        next.restore_session(&context).await.expect("signed out");
        assert_eq!(
            *keychain.calls.lock(),
            [
                ("write", session.key.clone()),
                ("read", session.key.clone()),
                ("delete", session.key.clone()),
            ]
        );
        assert!(!fs.is_file(&session.marker).await);
    }

    #[gpui::test]
    async fn zed_restore_never_opens_a_browser_on_failure(cx: &mut TestAppContext) {
        init_test(cx);
        let context = cx.to_async();
        let keychain = Arc::new(RecordingKeychain::default());
        let first = session_client(&keychain, cx);
        allow_test_login(&first);
        first
            .sign_in(false, &context)
            .await
            .expect("explicit sign-in");
        let next = session_client(&keychain, cx);
        keychain.deny.store(true, Ordering::SeqCst);
        assert!(next.restore_session(&context).await.is_err());
        keychain.deny.store(false, Ordering::SeqCst);
        next.http.as_fake().replace_handler(|_, _| async {
            Ok(http_client::Response::builder()
                .status(401)
                .body("".into())?)
        });
        next.restore_session(&context)
            .await
            .expect("expired session");
        assert!(next.user_id().is_none());
        assert!(keychain.stored.lock().is_none());
        keychain.calls.lock().clear();
        next.restore_session(&context).await.expect("revoked");
        assert!(keychain.calls.lock().is_empty());
    }

    #[gpui::test]
    async fn zed_keychain_write_and_delete_fail_closed(cx: &mut TestAppContext) {
        init_test(cx);
        let context = cx.to_async();
        let keychain = Arc::new(RecordingKeychain::default());
        let client = session_client(&keychain, cx);
        allow_test_login(&client);
        keychain.deny.store(true, Ordering::SeqCst);
        assert!(client.sign_in(false, &context).await.is_err());
        assert!(client.user_id().is_none());
        let next = session_client(&keychain, cx);
        next.restore_session(&context).await.expect("no marker");
        assert_eq!(keychain.calls.lock().len(), 1);
        keychain.deny.store(false, Ordering::SeqCst);
        client
            .sign_in(false, &context)
            .await
            .expect("explicit retry");
        keychain.deny.store(true, Ordering::SeqCst);
        assert!(client.sign_out_checked(&context).await.is_err());
        assert!(client.user_id().is_none());
        keychain.calls.lock().clear();
        next.restore_session(&context).await.expect("revoked");
        assert!(keychain.calls.lock().is_empty());
    }

    #[gpui::test]
    async fn sign_out_during_zed_restore_discards_late_validation(cx: &mut TestAppContext) {
        init_test(cx);
        let context = cx.to_async();
        let keychain = Arc::new(RecordingKeychain::default());
        let first = session_client(&keychain, cx);
        allow_test_login(&first);
        first
            .sign_in(false, &context)
            .await
            .expect("explicit sign-in");
        let client = session_client(&keychain, cx);
        let (started, waiting) = async_channel::bounded(1);
        let (resume, paused) = async_channel::bounded(1);
        client.http.as_fake().replace_handler(move |_, _| {
            let started = started.clone();
            let paused = paused.clone();
            async move {
                started.send(()).await?;
                paused.recv().await?;
                Ok(http_client::Response::new("".into()))
            }
        });
        let restore = cx.spawn({
            let client = client.clone();
            move |cx| async move { client.restore_session(&cx).await }
        });
        waiting.recv().await.expect("validating");
        client.sign_out_checked(&context).await.expect("sign out");
        resume.send(()).await.expect("unpause");
        assert!(restore.await.is_err());
        assert!(client.user_id().is_none());
        assert!(!client.cloud_client().has_credentials());
        assert!(client.status().borrow().is_signed_out());
    }

    #[gpui::test]
    fn zed_session_is_not_shared_with_headless_tools(cx: &mut TestAppContext) {
        init_test(cx);
        cx.update(|cx| {
            let tool = Client::production(cx);
            assert!(tool.zed_session.is_none());
            assert!(Client::desktop(cx).zed_session.is_some());
        });
    }

    #[gpui::test]
    async fn zed_session_ignores_previous_accounts_unauthorized_response(cx: &mut TestAppContext) {
        init_test(cx);
        let keychain = Arc::new(RecordingKeychain::default());
        let client = session_client(&keychain, cx);
        let context = cx.to_async();
        allow_test_login(&client);
        client.sign_in(false, &context).await.expect("first login");
        let (started, waiting) = async_channel::bounded(1);
        let (resume, paused) = async_channel::bounded(1);
        client.http.as_fake().replace_handler(move |_, request| {
            let started = started.clone();
            let paused = paused.clone();
            async move {
                if request.uri().path() == "/client/llm_tokens" {
                    started.send(()).await?;
                    paused.recv().await?;
                    Ok(http_client::Response::builder()
                        .status(401)
                        .body("".into())?)
                } else {
                    Ok(http_client::Response::builder()
                        .status(404)
                        .body("".into())?)
                }
            }
        });
        let _user_store = cx.new(|cx| UserStore::new(client.clone(), cx));
        let pending = cx.spawn({
            let client = client.clone();
            move |_| async move {
                client
                    .refresh_llm_token(&LlmApiToken::default(), OrganizationId("test".into()))
                    .await
            }
        });
        waiting.recv().await.expect("pending request");
        client
            .sign_out_checked(&context)
            .await
            .expect("first logout");
        client.override_authenticate(|_| {
            Task::ready(Ok(Credentials {
                user_id: 43,
                access_token: "second".to_owned(),
            }))
        });
        client.sign_in(false, &context).await.expect("second login");
        resume.send(()).await.expect("resume response");
        assert!(matches!(pending.await, Err(ClientApiError::Unauthorized)));
        cx.run_until_parked();
        assert_eq!(client.user_id(), Some(43));
        assert!(keychain.stored.lock().is_some());
        client.request_sign_out();
        cx.run_until_parked();
        assert_eq!(client.user_id(), None);
        assert!(keychain.stored.lock().is_none());
    }

    #[test]
    fn proxy_rejects_unsupported_manual_scheme() {
        let settings = ProxySettings {
            proxy: Some("ftp://proxy.invalid:8080".into()),
        };
        assert!(settings.resolve_proxy(LocalProxy::default).https.is_none());
    }

    #[test]
    fn test_proxy_settings_trims_and_ignores_empty_proxy() {
        let mut content = SettingsContent::default();
        content.proxy = Some("   ".to_owned());
        assert_eq!(ProxySettings::from_settings(&content).proxy, None);

        content.proxy = Some("http://127.0.0.1:10809".to_owned());
        assert_eq!(
            ProxySettings::from_settings(&content).proxy.as_deref(),
            Some("http://127.0.0.1:10809")
        );
    }

    #[gpui::test(iterations = 10)]
    async fn test_reconnection(cx: &mut TestAppContext) {
        init_test(cx);
        let user_id = 5;
        let client = cx.update(|cx| {
            Client::new(
                Arc::new(FakeSystemClock::new()),
                FakeHttpClient::with_404_response(),
                cx,
            )
        });
        let server = FakeServer::for_client(user_id, &client, cx).await;
        let mut status = client.status();
        assert!(matches!(
            status.next().await,
            Some(Status::Connected { .. })
        ));
        assert_eq!(server.auth_count(), 1);

        server.forbid_connections();
        server.disconnect();
        while !matches!(status.next().await, Some(Status::ReconnectionError { .. })) {}

        server.allow_connections();
        cx.executor().advance_clock(Duration::from_secs(10));
        while !matches!(status.next().await, Some(Status::Connected { .. })) {}
        assert_eq!(server.auth_count(), 1); // Client reused the cached credentials when reconnecting

        server.forbid_connections();
        server.disconnect();
        while !matches!(status.next().await, Some(Status::ReconnectionError { .. })) {}

        // Clear cached credentials after authentication fails
        server.roll_access_token();
        server.allow_connections();
        cx.executor().run_until_parked();
        cx.executor().advance_clock(Duration::from_secs(10));
        while !matches!(status.next().await, Some(Status::Connected { .. })) {}
        assert_eq!(server.auth_count(), 2); // Client re-authenticated due to an invalid token
    }

    #[gpui::test(iterations = 10)]
    async fn test_auth_failure_during_reconnection(cx: &mut TestAppContext) {
        init_test(cx);
        let http_client = FakeHttpClient::with_200_response();
        let client =
            cx.update(|cx| Client::new(Arc::new(FakeSystemClock::new()), http_client.clone(), cx));
        let server = FakeServer::for_client(42, &client, cx).await;
        let mut status = client.status();
        assert!(matches!(
            status.next().await,
            Some(Status::Connected { .. })
        ));
        assert_eq!(server.auth_count(), 1);

        // Simulate an auth failure during reconnection.
        http_client
            .as_fake()
            .replace_handler(|_, _request| async move {
                Ok(http_client::Response::builder()
                    .status(503)
                    .body("".into())
                    .unwrap())
            });
        server.disconnect();
        while !matches!(status.next().await, Some(Status::ReconnectionError { .. })) {}

        // Restore the ability to authenticate.
        http_client
            .as_fake()
            .replace_handler(|_, _request| async move {
                Ok(http_client::Response::builder()
                    .status(200)
                    .body("".into())
                    .unwrap())
            });
        cx.executor().advance_clock(Duration::from_secs(10));
        while !matches!(status.next().await, Some(Status::Connected { .. })) {}
        assert_eq!(server.auth_count(), 1); // Client reused the cached credentials when reconnecting
    }

    #[gpui::test(iterations = 10)]
    async fn test_connection_timeout(executor: BackgroundExecutor, cx: &mut TestAppContext) {
        init_test(cx);
        let user_id = 5;
        let client = cx.update(|cx| {
            Client::new(
                Arc::new(FakeSystemClock::new()),
                FakeHttpClient::with_404_response(),
                cx,
            )
        });
        let mut status = client.status();

        // Time out when client tries to connect.
        client.override_authenticate(move |cx| {
            cx.background_spawn(async move {
                Ok(Credentials {
                    user_id,
                    access_token: "token".into(),
                })
            })
        });
        client.override_establish_connection(|_, cx| {
            cx.background_spawn(async move {
                future::pending::<()>().await;
                unreachable!()
            })
        });
        let auth_and_connect = cx.spawn({
            let client = client.clone();
            |cx| async move { client.connect(false, &cx).await }
        });
        executor.run_until_parked();
        assert!(matches!(status.next().await, Some(Status::Connecting)));

        executor.advance_clock(CONNECTION_TIMEOUT);
        assert!(matches!(status.next().await, Some(Status::ConnectionError)));
        auth_and_connect.await.into_response().unwrap_err();

        // Allow the connection to be established.
        let server = FakeServer::for_client(user_id, &client, cx).await;
        assert!(matches!(
            status.next().await,
            Some(Status::Connected { .. })
        ));

        // Disconnect client.
        server.forbid_connections();
        server.disconnect();
        while !matches!(status.next().await, Some(Status::ReconnectionError { .. })) {}

        // Time out when re-establishing the connection.
        server.allow_connections();
        client.override_establish_connection(|_, cx| {
            cx.background_spawn(async move {
                future::pending::<()>().await;
                unreachable!()
            })
        });
        executor.advance_clock(2 * INITIAL_RECONNECTION_DELAY);
        assert!(matches!(status.next().await, Some(Status::Reconnecting)));

        executor.advance_clock(CONNECTION_TIMEOUT);
        assert!(matches!(
            status.next().await,
            Some(Status::ReconnectionError { .. })
        ));
    }

    #[gpui::test(iterations = 10)]
    async fn test_reauthenticate_only_if_unauthorized(cx: &mut TestAppContext) {
        init_test(cx);
        let auth_count = Arc::new(Mutex::new(0));
        let http_client = FakeHttpClient::create(|_request| async move {
            Ok(http_client::Response::builder()
                .status(200)
                .body("".into())
                .unwrap())
        });
        let client =
            cx.update(|cx| Client::new(Arc::new(FakeSystemClock::new()), http_client.clone(), cx));
        client.override_authenticate({
            let auth_count = auth_count.clone();
            move |cx| {
                let auth_count = auth_count.clone();
                cx.background_spawn(async move {
                    *auth_count.lock() += 1;
                    Ok(Credentials {
                        user_id: 1,
                        access_token: auth_count.lock().to_string(),
                    })
                })
            }
        });

        let credentials = client.sign_in(false, &cx.to_async()).await.unwrap();
        assert_eq!(*auth_count.lock(), 1);
        assert_eq!(credentials.access_token, "1");

        // If credentials are still valid, signing in doesn't trigger authentication.
        let credentials = client.sign_in(false, &cx.to_async()).await.unwrap();
        assert_eq!(*auth_count.lock(), 1);
        assert_eq!(credentials.access_token, "1");

        // If the server is unavailable, signing in doesn't trigger authentication.
        http_client
            .as_fake()
            .replace_handler(|_, _request| async move {
                Ok(http_client::Response::builder()
                    .status(503)
                    .body("".into())
                    .unwrap())
            });
        client.sign_in(false, &cx.to_async()).await.unwrap_err();
        assert_eq!(*auth_count.lock(), 1);

        // If credentials became invalid, signing in triggers authentication.
        http_client
            .as_fake()
            .replace_handler(|_, request| async move {
                let credentials = parse_authorization_header(&request).unwrap();
                if credentials.access_token == "2" {
                    Ok(http_client::Response::builder()
                        .status(200)
                        .body("".into())
                        .unwrap())
                } else {
                    Ok(http_client::Response::builder()
                        .status(401)
                        .body("".into())
                        .unwrap())
                }
            });
        let credentials = client.sign_in(false, &cx.to_async()).await.unwrap();
        assert_eq!(*auth_count.lock(), 2);
        assert_eq!(credentials.access_token, "2");
    }

    #[gpui::test]
    async fn test_sign_in_reports_connection_failure(cx: &mut TestAppContext) {
        init_test(cx);
        let http_client = FakeHttpClient::create(|_request| async move {
            Ok(http_client::Response::builder()
                .status(200)
                .body("".into())
                .unwrap())
        });
        let client =
            cx.update(|cx| Client::new(Arc::new(FakeSystemClock::new()), http_client.clone(), cx));
        client.override_authenticate(move |cx| {
            cx.background_spawn(async move {
                Ok(Credentials {
                    user_id: 1,
                    access_token: "token".into(),
                })
            })
        });

        // Sign in once so that the credentials are cached on the client.
        client.sign_in(false, &cx.to_async()).await.unwrap();

        // Simulate a transport-level failure (DNS/TCP/TLS/timeout) where the
        // request never receives a response while validating cached credentials.
        http_client
            .as_fake()
            .replace_handler(|_, _request| async move {
                Err(anyhow!("connection reset by peer").context("boom"))
            });

        let error = client.sign_in(false, &cx.to_async()).await.unwrap_err();

        assert_eq!(
            format!("{error:#}"),
            "failed to validate credentials: boom: connection reset by peer"
        );
    }

    #[gpui::test(iterations = 10)]
    async fn test_authenticating_more_than_once(
        cx: &mut TestAppContext,
        executor: BackgroundExecutor,
    ) {
        init_test(cx);
        let auth_count = Arc::new(Mutex::new(0));
        let dropped_auth_count = Arc::new(Mutex::new(0));
        let client = cx.update(|cx| {
            Client::new(
                Arc::new(FakeSystemClock::new()),
                FakeHttpClient::with_404_response(),
                cx,
            )
        });
        client.override_authenticate({
            let auth_count = auth_count.clone();
            let dropped_auth_count = dropped_auth_count.clone();
            move |cx| {
                let auth_count = auth_count.clone();
                let dropped_auth_count = dropped_auth_count.clone();
                cx.background_spawn(async move {
                    *auth_count.lock() += 1;
                    let _drop = util::defer(move || *dropped_auth_count.lock() += 1);
                    future::pending::<()>().await;
                    unreachable!()
                })
            }
        });

        let _authenticate = cx.spawn({
            let client = client.clone();
            move |cx| async move { client.connect(false, &cx).await }
        });
        executor.run_until_parked();
        assert_eq!(*auth_count.lock(), 1);
        assert_eq!(*dropped_auth_count.lock(), 0);

        let _authenticate = cx.spawn(|cx| async move { client.connect(false, &cx).await });
        executor.run_until_parked();
        assert_eq!(*auth_count.lock(), 2);
        assert_eq!(*dropped_auth_count.lock(), 1);
    }

    #[gpui::test]
    async fn test_subscribing_to_entity(cx: &mut TestAppContext) {
        init_test(cx);
        let user_id = 5;
        let client = cx.update(|cx| {
            Client::new(
                Arc::new(FakeSystemClock::new()),
                FakeHttpClient::with_404_response(),
                cx,
            )
        });
        let server = FakeServer::for_client(user_id, &client, cx).await;

        let (done_tx1, done_rx1) = async_channel::unbounded();
        let (done_tx2, done_rx2) = async_channel::unbounded();
        AnyProtoClient::from(client.clone()).add_entity_message_handler(
            move |entity: Entity<TestEntity>, _: TypedEnvelope<proto::JoinProject>, cx| {
                match entity.read_with(&cx, |entity, _| entity.id) {
                    1 => done_tx1.try_send(()).unwrap(),
                    2 => done_tx2.try_send(()).unwrap(),
                    _ => unreachable!(),
                }
                async { Ok(()) }
            },
        );
        let entity1 = cx.new(|_| TestEntity {
            id: 1,
            subscription: None,
        });
        let entity2 = cx.new(|_| TestEntity {
            id: 2,
            subscription: None,
        });
        let entity3 = cx.new(|_| TestEntity {
            id: 3,
            subscription: None,
        });

        let _subscription1 = client
            .subscribe_to_entity(1)
            .unwrap()
            .set_entity(&entity1, &cx.to_async());
        let _subscription2 = client
            .subscribe_to_entity(2)
            .unwrap()
            .set_entity(&entity2, &cx.to_async());
        // Ensure dropping a subscription for the same entity type still allows receiving of
        // messages for other entity IDs of the same type.
        let subscription3 = client
            .subscribe_to_entity(3)
            .unwrap()
            .set_entity(&entity3, &cx.to_async());
        drop(subscription3);

        server.send(proto::JoinProject {
            project_id: 1,
            committer_name: None,
            committer_email: None,
            features: Vec::new(),
        });
        server.send(proto::JoinProject {
            project_id: 2,
            committer_name: None,
            committer_email: None,
            features: Vec::new(),
        });
        done_rx1.recv().await.unwrap();
        done_rx2.recv().await.unwrap();
    }

    #[gpui::test]
    async fn test_subscribing_after_dropping_subscription(cx: &mut TestAppContext) {
        init_test(cx);
        let user_id = 5;
        let client = cx.update(|cx| {
            Client::new(
                Arc::new(FakeSystemClock::new()),
                FakeHttpClient::with_404_response(),
                cx,
            )
        });
        let server = FakeServer::for_client(user_id, &client, cx).await;

        let entity = cx.new(|_| TestEntity::default());
        let (done_tx1, _done_rx1) = async_channel::unbounded();
        let (done_tx2, done_rx2) = async_channel::unbounded();
        let subscription1 = client.add_message_handler(
            entity.downgrade(),
            move |_, _: TypedEnvelope<proto::Ping>, _| {
                done_tx1.try_send(()).unwrap();
                async { Ok(()) }
            },
        );
        drop(subscription1);
        let _subscription2 = client.add_message_handler(
            entity.downgrade(),
            move |_, _: TypedEnvelope<proto::Ping>, _| {
                done_tx2.try_send(()).unwrap();
                async { Ok(()) }
            },
        );
        server.send(proto::Ping {});
        done_rx2.recv().await.unwrap();
    }

    #[gpui::test]
    async fn test_dropping_subscription_in_handler(cx: &mut TestAppContext) {
        init_test(cx);
        let user_id = 5;
        let client = cx.update(|cx| {
            Client::new(
                Arc::new(FakeSystemClock::new()),
                FakeHttpClient::with_404_response(),
                cx,
            )
        });
        let server = FakeServer::for_client(user_id, &client, cx).await;

        let entity = cx.new(|_| TestEntity::default());
        let (done_tx, done_rx) = async_channel::unbounded();
        let subscription = client.add_message_handler(
            entity.clone().downgrade(),
            move |entity: Entity<TestEntity>, _: TypedEnvelope<proto::Ping>, mut cx| {
                entity
                    .update(&mut cx, |entity, _| entity.subscription.take())
                    .unwrap();
                done_tx.try_send(()).unwrap();
                async { Ok(()) }
            },
        );
        entity.update(cx, |entity, _| {
            entity.subscription = Some(subscription);
        });
        server.send(proto::Ping {});
        done_rx.recv().await.unwrap();
    }

    #[derive(Default)]
    struct TestEntity {
        id: usize,
        subscription: Option<Subscription>,
    }

    fn init_test(cx: &mut TestAppContext) {
        let fs = fs::FakeFs::new(cx.executor());
        cx.update(|cx| {
            <dyn fs::Fs>::set_global(fs, cx);
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
        });
    }
}
