use super::{
    NativeProvider, auth, codex,
    launch::{self, Launch, Trust},
    wire::Wire,
};
use crate::{AgentServer, AgentServerDelegate, CustomAgentServer};
use agent_client_protocol::schema::ProtocolVersion;
use anyhow::{Result, ensure};
use gpui::{App, AppContext as _, Entity, Task};
use project::{DisableAiSettings, Project, agent_server_store::ExternalAgentSource};
use serde::Deserialize;
use serde_json::json;
use settings::{Settings as _, SettingsLocation};
use std::time::Duration;
use util::rel_path::RelPath;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NativeIdentity {
    ChatGpt,
    CodexApiKey,
    AnthropicApiKey,
    OpenCodeProvider,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NativeConnectionError {
    LocalProjectRequired,
    SingleFolderRequired,
    TrustRequired,
    Disabled,
    SignInRequired,
    Dependencies,
    Connection,
    Timeout,
}

#[derive(Debug, PartialEq, Eq)]
pub struct NativeConnectionReport {
    pub identity: NativeIdentity,
    pub version: Option<String>,
    pub models: usize,
    pub default_model: Option<String>,
    pub supports_project_overview: bool,
}

pub struct AcpConnectionReport {
    pub protocol: &'static str,
    pub version: Option<String>,
    pub supports_load: bool,
    pub supports_resume: bool,
    pub session_options: bool,
    pub stdio_mcp: bool,
    pub supports_fork: bool,
}

impl AcpConnectionReport {
    fn from_handshake(connection: std::rc::Rc<dyn acp_thread::AgentConnection>) -> Self {
        let (session_options, stdio_mcp) =
            if let Some(v1) = connection.clone().downcast::<crate::AcpConnection>() {
                (v1.supports_initial_config_options(), true)
            } else if let Some(v2) = connection.clone().downcast::<crate::AcpV2Connection>() {
                let session = v2.initialize_response().capabilities.session.as_ref();
                (
                    session.is_some_and(|session| session.options.is_some()),
                    session
                        .and_then(|session| session.mcp.as_ref())
                        .is_some_and(|mcp| mcp.stdio.is_some()),
                )
            } else {
                (false, false)
            };
        Self {
            protocol: match connection.protocol_version() {
                Some(ProtocolVersion::V1) => "ACP v1",
                Some(ProtocolVersion::V2) => "ACP v2",
                _ => "ACP",
            },
            version: connection
                .agent_version()
                .map(|value| value.to_string())
                .filter(|version| valid_version(version)),
            supports_load: connection.supports_load_session(),
            supports_resume: connection.supports_resume_session(),
            session_options,
            stdio_mcp,
            supports_fork: connection.supports_fork_session(),
        }
    }
}

fn check_project(project: &Entity<Project>, cx: &mut App) -> Result<Trust, NativeConnectionError> {
    use NativeConnectionError::*;
    let target = project.read(cx);
    if !target.is_local() || target.is_shared() {
        return Err(LocalProjectRequired);
    }
    let root = {
        let mut trees = target.visible_worktrees(cx);
        let Some(root) = trees.next().filter(|tree| !tree.read(cx).is_single_file()) else {
            return Err(SingleFolderRequired);
        };
        if trees.next().is_some() {
            return Err(SingleFolderRequired);
        }
        root
    };
    let location = SettingsLocation {
        worktree_id: root.read(cx).id(),
        path: RelPath::empty(),
    };
    if DisableAiSettings::get_global(cx).disable_ai
        || DisableAiSettings::get(Some(location), cx).disable_ai
    {
        return Err(Disabled);
    }
    Trust::new(project, &target.default_path_list(cx), cx).map_err(|_| TrustRequired)
}

impl CustomAgentServer {
    pub fn test_connection(
        &self,
        project: Entity<Project>,
        source: ExternalAgentSource,
        cx: &mut App,
    ) -> Task<Result<AcpConnectionReport, NativeConnectionError>> {
        use NativeConnectionError::*;
        let trust = match check_project(&project, cx) {
            Ok(trust) => trust,
            Err(error) => return Task::ready(Err(error)),
        };
        let store = project.read(cx).agent_server_store().clone();
        let agent_id = self.agent_id();
        if store.read(cx).agent_source(&agent_id) != Some(source) {
            return Task::ready(Err(Dependencies));
        }
        let delegate = AgentServerDelegate::new(store.clone(), None, None);
        let handshake = self.connect(delegate, project.clone(), cx);
        let timeout = cx.background_executor().timer(Duration::from_secs(35));
        cx.spawn(async move |cx| {
            let revoked = trust.revoked.clone();
            let connection = smol::future::or(
                async { handshake.await.map_err(|_| Connection) },
                smol::future::or(
                    async {
                        revoked.recv().await.ok();
                        Err(TrustRequired)
                    },
                    async {
                        timeout.await;
                        Err(Timeout)
                    },
                ),
            )
            .await?;
            let report = AcpConnectionReport::from_handshake(connection.clone());
            connection.shutdown();
            cx.update(|cx| {
                trust.check(cx).map_err(|_| TrustRequired)?;
                if store.read(cx).agent_source(&agent_id) != Some(source) {
                    return Err(Dependencies);
                }
                Ok(report)
            })
        })
    }
}

fn valid_version(version: &str) -> bool {
    version.len() <= 32
        && version.split('.').count() == 3
        && version.split('.').all(|part| part.parse::<u32>().is_ok())
}

impl NativeProvider {
    /// The diagnostic owns a short-lived transport. Opening a normal session
    /// here would create history and acquire a writer even without a prompt.
    pub fn test_connection(
        self,
        project: Entity<Project>,
        cx: &mut App,
    ) -> Task<Result<NativeConnectionReport, NativeConnectionError>> {
        use NativeConnectionError::*;
        let trust = match check_project(&project, cx) {
            Ok(trust) => trust,
            Err(error) => return Task::ready(Err(error)),
        };
        let Ok(tree) = trust.project_root(cx) else {
            return Task::ready(Err(TrustRequired));
        };
        let root = tree.read(cx).abs_path();
        let version = release_channel::AppVersion::global(cx).to_string();
        let epoch = auth::identity_epoch();
        cx.spawn(async move |cx| {
            let cwd = smol::fs::canonicalize(root)
                .await
                .map_err(|_| SingleFolderRequired)?;
            let sdk = match self {
                Self::Codex => None,
                Self::Claude | Self::OpenCode => Some(
                    launch::prepare_sdk(self, &project, &cwd, false, cx)
                        .await
                        .map_err(|error| {
                            if error.is::<launch::IncompatibleOpenCode>() {
                                cx.update(|cx| {
                                    super::status::NativeRuntimeActivity::failed(self, &error, cx)
                                });
                            }
                            Dependencies
                        })?,
                ),
            };
            cx.update(|cx| trust.check(cx)).map_err(|_| TrustRequired)?;
            let revoked = trust.revoked.clone();
            let executor = cx.background_executor().clone();
            let outcome = cx
                .background_spawn(async move {
                    let launch = launch::prepare(self, cwd, sdk, executor.clone())
                        .map_err(|_| Dependencies)?;
                    if revoked.is_closed() {
                        return Err(TrustRequired);
                    }
                    smol::future::or(
                        async {
                            inspect(self, launch, &version).await.map_err(|error| {
                                if error.is::<acp_thread::AuthRequired>() {
                                    SignInRequired
                                } else {
                                    Connection
                                }
                            })
                        },
                        smol::future::or(
                            async {
                                revoked.recv().await.ok();
                                Err(TrustRequired)
                            },
                            async {
                                executor.timer(Duration::from_secs(35)).await;
                                Err(Timeout)
                            },
                        ),
                    )
                    .await
                })
                .await;
            cx.update(|cx| trust.check(cx)).map_err(|_| TrustRequired)?;
            if self == Self::Codex && epoch != auth::identity_epoch() {
                return Err(SignInRequired);
            }
            outcome
        })
    }
}

#[derive(Deserialize)]
struct Probe {
    version: Option<String>,
    models: usize,
    model: Option<String>,
}

async fn inspect(
    provider: NativeProvider,
    launch: Launch,
    client_version: &str,
) -> Result<NativeConnectionReport> {
    let params = json!({"cwd":launch.protocol_cwd(),"executable":launch.executable});
    let mut wire = Wire::spawn(launch)?;
    let result = async {
        let (identity, probe, supports_project_overview) = match provider {
            NativeProvider::Codex => {
                let version = codex::initialize(&mut wire, client_version).await?;
                let account = codex::account(&mut wire).await?;
                let mut model = None;
                let mut models = 0;
                codex::for_each_page(
                    &mut wire,
                    "model/list",
                    json!({"modelProvider":"openai","limit":100}),
                    |page| {
                        for item in page {
                            let is_default = item["isDefault"] == true;
                            if let Some(entry) = codex::model(item) {
                                models += 1;
                                if is_default {
                                    model = Some(entry.id);
                                }
                            }
                        }
                        Ok(())
                    },
                )
                .await?;
                ensure!(account.is_current(), "Codex account changed");
                let identity = if account.is_chatgpt() {
                    NativeIdentity::ChatGpt
                } else {
                    NativeIdentity::CodexApiKey
                };
                let overview = wire.experimental && codex::at_least(&version, 179);
                (
                    identity,
                    Probe {
                        version: Some(version),
                        models,
                        model,
                    },
                    overview,
                )
            }
            NativeProvider::Claude | NativeProvider::OpenCode => {
                let identity = if provider == NativeProvider::Claude {
                    NativeIdentity::AnthropicApiKey
                } else {
                    NativeIdentity::OpenCodeProvider
                };
                let probe = serde_json::from_value(wire.call("diagnose", params).await?)?;
                (identity, probe, false)
            }
        };
        Ok(NativeConnectionReport {
            identity,
            version: probe.version.filter(|version| valid_version(version)),
            models: probe.models,
            default_model: probe.model.filter(|id| {
                !id.is_empty()
                    && id.len() <= 128
                    && id
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || b"-_.:/".contains(&byte))
            }),
            supports_project_overview,
        })
    }
    .await;
    wire.shutdown().await;
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[gpui::test]
    async fn diagnostics_require_trust_and_do_not_authenticate_or_load_acp_history(
        cx: &mut gpui::TestAppContext,
    ) {
        use std::sync::atomic::Ordering;
        let (project, _, _lease) = super::super::tests::trusted_fixture_project(cx).await;
        let harness = crate::connect_fake_acp_connection(project.clone(), cx).await;
        let report = AcpConnectionReport::from_handshake(harness.connection.clone());
        assert_eq!(report.protocol, "ACP v1");
        assert!(report.supports_load);
        assert!(report.stdio_mcp);
        assert!(!report.session_options);
        assert!(!report.supports_fork);
        assert!(report.version.is_none());
        assert_eq!(harness.load_session_count.load(Ordering::SeqCst), 0);
        assert_eq!(harness.authenticate_count.load(Ordering::SeqCst), 0);
        assert_eq!(harness.logout_count.load(Ordering::SeqCst), 0);
        cx.update(|cx| {
            cx.remove_global::<project::trusted_worktrees::TrustedWorktrees>();
        });
        for provider in NativeProvider::ALL {
            let check = cx.update(|cx| provider.test_connection(project.clone(), cx));
            assert_eq!(check.await, Err(NativeConnectionError::TrustRequired));
        }
        let check = cx.update(|cx| {
            CustomAgentServer::new("test".into()).test_connection(
                project,
                ExternalAgentSource::Custom,
                cx,
            )
        });
        assert!(matches!(
            check.await,
            Err(NativeConnectionError::TrustRequired)
        ));
    }

    #[test]
    fn diagnostic_only_negotiates_identity_and_catalog() -> Result<()> {
        smol::block_on(async {
            let root = tempfile::tempdir()?;
            let trace = root.path().join("requests");
            let mut command = std::process::Command::new(which::which("node")?);
            command.env_clear().current_dir(root.path()).args([
                "-e",
                r#"
                const lines = require('node:readline').createInterface({input: process.stdin});
                lines.on('line', line => {
                    const {id, method, params} = JSON.parse(line);
                    require('node:fs').appendFileSync('requests', method + '\n');
                    const reply = result => console.log(JSON.stringify({id, result}));
                    switch (method) {
                        case 'initialize': return reply({userAgent:'luma/0.179.0 fixture'});
                        case 'initialized': return;
                        case 'account/read':
                            if (params.refreshToken !== false) process.exit(1);
                            return reply({account:{type:'chatgpt'},userId:'private'});
                        case 'model/list': return reply(params.cursor ?
                            {data:[{model:'other'}]} :
                            {data:[{model:'selected',isDefault:true}], nextCursor:'next'});
                        default: process.exit(1);
                    }
                });
            "#,
            ]);
            let launch = Launch {
                command,
                cwd: root.path().to_owned(),
                executable: None,
                module: None,
                executor: super::super::tests::executor(),
            };
            let report = inspect(NativeProvider::Codex, launch, "test").await?;
            assert_eq!(report.identity, NativeIdentity::ChatGpt);
            assert_eq!(report.version.as_deref(), Some("0.179.0"));
            assert_eq!(report.models, 2);
            assert_eq!(report.default_model.as_deref(), Some("selected"));
            assert!(report.supports_project_overview);
            assert!(!format!("{report:?}").contains("private"));
            assert_eq!(
                std::fs::read_to_string(trace)?,
                "initialize\ninitialized\naccount/read\nmodel/list\nmodel/list\n"
            );
            Ok(())
        })
    }
}
