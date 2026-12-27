mod acp;
pub mod code;
mod custom;
mod native;
pub mod resources;
pub mod session;
pub use native::catalog::{
    ClaudeAccounting, ClaudeUsage, NativeCatalog, OpenCodeInfo, OpenCodeUsage, QuotaSnapshot,
};
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub use native::ide::terminal::{TerminalPairing, TerminalPairing as ClaudePairing};
pub use native::ide::{
    SessionTools,
    acp::{AcpIdeStatus, AcpIdeTools},
};
pub use native::operations as session_operations;

pub use native::{
    NativeProvider,
    diagnostics::{
        AcpConnectionReport, NativeConnectionError, NativeConnectionReport, NativeIdentity,
    },
    launch::{NativeRuntimeDependencies, NativeSdkStatus},
    permissions::{NativePermissionMode, NativePermissions},
    status::{NativeRuntimeActivity, NativeRuntimeFailure, NativeRuntimeStatus},
};

#[cfg(any(test, feature = "test-support"))]
pub mod e2e_tests;

use collections::HashSet;
pub use custom::*;
use fs::Fs;
use project::{AgentId, Project, agent_server_store::AgentServerStore};

use acp_thread::AgentConnection;
use agent_client_protocol::v2::schema as acp_v2;
use anyhow::Result;
use gpui::{App, Entity, Task};
use settings::AgentConfigOptionValue;
use std::{any::Any, rc::Rc, sync::Arc};

#[cfg(any(test, feature = "test-support"))]
pub use acp::test_support::{
    FakeAcpAgentServer, FakeAcpConnectionHarness, connect_fake_acp_connection,
};
pub use acp::{
    AcpConnection, AcpDebugMessage, AcpDebugMessageContent, AcpDebugMessageDirection,
    AcpV2Connection, DecodedTerminalNotification, DecodedTerminalUpdate,
    GEMINI_TERMINAL_AUTH_METHOD_ID, acp_preference_allowed, v2_terminal_client_builder,
};

pub struct AgentServerDelegate {
    store: Entity<AgentServerStore>,
    new_version_available: Option<watch::Sender<Option<String>>>,
    loading_status: Option<watch::Sender<Option<String>>>,
}

impl AgentServerDelegate {
    pub fn new(
        store: Entity<AgentServerStore>,
        new_version_tx: Option<watch::Sender<Option<String>>>,
        loading_status_tx: Option<watch::Sender<Option<String>>>,
    ) -> Self {
        Self {
            store,
            new_version_available: new_version_tx,
            loading_status: loading_status_tx,
        }
    }
}

pub trait AgentServer: Send {
    fn logo(&self) -> ui::IconName;
    fn agent_id(&self) -> AgentId;
    fn connect(
        &self,
        delegate: AgentServerDelegate,
        project: Entity<Project>,
        cx: &mut App,
    ) -> Task<Result<Rc<dyn AgentConnection>>>;

    fn into_any(self: Rc<Self>) -> Rc<dyn Any>;

    fn default_mode(&self, _cx: &App) -> Option<acp_v2::SessionConfigValueId> {
        None
    }

    fn set_default_mode(
        &self,
        _mode_id: Option<acp_v2::SessionConfigValueId>,
        _fs: Arc<dyn Fs>,
        _cx: &mut App,
    ) {
    }

    fn default_config_option(&self, _config_id: &str, _cx: &App) -> Option<AgentConfigOptionValue> {
        None
    }

    fn set_default_config_option(
        &self,
        _config_id: &str,
        _value: Option<AgentConfigOptionValue>,
        _fs: Arc<dyn Fs>,
        _cx: &mut App,
    ) {
    }

    fn favorite_config_option_value_ids(
        &self,
        _config_id: &acp_v2::SessionConfigId,
        _cx: &mut App,
    ) -> HashSet<acp_v2::SessionConfigValueId> {
        HashSet::default()
    }

    fn toggle_favorite_config_option_value(
        &self,
        _config_id: acp_v2::SessionConfigId,
        _value_id: acp_v2::SessionConfigValueId,
        _should_be_favorite: bool,
        _fs: Arc<dyn Fs>,
        _cx: &App,
    ) {
    }
}

impl dyn AgentServer {
    pub fn downcast<T: 'static + AgentServer + Sized>(self: Rc<Self>) -> Option<Rc<T>> {
        self.into_any().downcast().ok()
    }
}
