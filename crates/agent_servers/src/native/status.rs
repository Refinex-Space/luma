use super::{NativeProvider, runtime::Command};
use collections::HashMap;
use gpui::{App, AppContext as _, Entity, EntityId, Global, Task};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum NativeRuntimeFailure {
    SignIn,
    Incompatible,
    Connection,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct NativeRuntimeStatus {
    pub connecting: usize,
    pub connected: usize,
    pub disconnected: usize,
    pub last_failure: Option<NativeRuntimeFailure>,
}

enum Phase {
    Connecting,
    Connected,
    Disconnected,
}

/// Settings spans workspaces. Keep only process state here, never projects,
/// provider session identifiers, account data or the original error.
#[derive(Default)]
pub struct NativeRuntimeActivity {
    sessions: HashMap<EntityId, (NativeProvider, Phase)>,
    failures: HashMap<NativeProvider, NativeRuntimeFailure>,
}

impl Global for NativeRuntimeActivity {}

impl NativeProvider {
    pub fn status(self, cx: &App) -> NativeRuntimeStatus {
        let mut status = NativeRuntimeStatus::default();
        if let Some(activity) = cx.try_global::<NativeRuntimeActivity>() {
            status.last_failure = activity.failures.get(&self).copied();
            for (provider, phase) in activity.sessions.values() {
                if self == *provider {
                    match phase {
                        Phase::Connecting => status.connecting += 1,
                        Phase::Connected => status.connected += 1,
                        Phase::Disconnected => status.disconnected += 1,
                    }
                }
            }
        }
        status
    }
}

impl NativeRuntimeActivity {
    pub(super) fn failed(provider: NativeProvider, error: &anyhow::Error, cx: &mut App) {
        let failure = if error.is::<acp_thread::AuthRequired>() {
            NativeRuntimeFailure::SignIn
        } else if error.is::<super::launch::IncompatibleOpenCode>() {
            NativeRuntimeFailure::Incompatible
        } else {
            NativeRuntimeFailure::Connection
        };
        cx.default_global::<Self>()
            .failures
            .insert(provider, failure);
    }

    pub(super) fn signed_in(cx: &mut App) {
        cx.default_global::<Self>()
            .failures
            .remove(&NativeProvider::Codex);
    }
}

pub(super) struct SessionActivity {
    _disconnect: Option<Task<()>>,
}

impl SessionActivity {
    pub(super) fn connecting(provider: NativeProvider, cx: &mut App) -> Entity<Self> {
        Self::track(provider, None, cx)
    }

    pub(super) fn connected(
        provider: NativeProvider,
        commands: async_channel::Sender<Command>,
        cx: &mut App,
    ) -> Entity<Self> {
        Self::track(provider, Some(commands), cx)
    }

    fn track(
        provider: NativeProvider,
        commands: Option<async_channel::Sender<Command>>,
        cx: &mut App,
    ) -> Entity<Self> {
        cx.new(|cx| {
            let id = cx.entity_id();
            let activity = cx.default_global::<NativeRuntimeActivity>();
            let phase = if commands.is_some() {
                activity.failures.remove(&provider);
                Phase::Connected
            } else {
                Phase::Connecting
            };
            activity.sessions.insert(id, (provider, phase));
            // A session can vanish via shutdown, cancellation or thread release,
            // without going through AgentConnection::close_session.
            cx.on_release(move |_, cx| {
                cx.default_global::<NativeRuntimeActivity>()
                    .sessions
                    .remove(&id);
            })
            .detach();
            let disconnect = commands.map(|commands| {
                cx.spawn(async move |_, cx| {
                    commands.closed().await;
                    cx.update(|cx| {
                        if let Some((_, phase)) = cx
                            .default_global::<NativeRuntimeActivity>()
                            .sessions
                            .get_mut(&id)
                        {
                            *phase = Phase::Disconnected;
                        }
                    });
                })
            });
            Self {
                _disconnect: disconnect,
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::TestAppContext;

    #[gpui::test]
    fn native_runtime_status_follows_each_session(cx: &mut TestAppContext) {
        let provider = NativeProvider::Codex;
        let first = cx.update(|cx| SessionActivity::connecting(provider, cx));
        let second = cx.update(|cx| SessionActivity::connecting(provider, cx));
        cx.update(|cx| assert_eq!(provider.status(cx).connecting, 2));
        cx.update(|_| drop(first));
        cx.run_until_parked();
        cx.update(|cx| assert_eq!(provider.status(cx).connecting, 1));
        cx.update(|_| drop(second));
        let (commands, receiver) = async_channel::bounded(1);
        let (other_commands, _other_receiver) = async_channel::bounded(1);
        let first = cx.update(|cx| SessionActivity::connected(provider, commands, cx));
        let second = cx.update(|cx| SessionActivity::connected(provider, other_commands, cx));
        cx.run_until_parked();
        cx.update(|cx| {
            assert_eq!(provider.status(cx).connected, 2);
            assert_eq!(provider.status(cx).connecting, 0);
            assert_eq!(
                NativeProvider::Claude.status(cx),
                NativeRuntimeStatus::default()
            );
        });
        drop(receiver);
        cx.run_until_parked();
        cx.update(|cx| {
            assert_eq!(provider.status(cx).connected, 1);
            assert_eq!(provider.status(cx).disconnected, 1);
        });
        cx.update(|_| drop((first, second)));
        cx.run_until_parked();
        cx.update(|cx| assert_eq!(provider.status(cx), NativeRuntimeStatus::default()));
    }

    #[gpui::test]
    fn native_runtime_status_does_not_infer_sign_in(cx: &mut TestAppContext) {
        let provider = NativeProvider::Codex;
        cx.update(|cx| {
            NativeRuntimeActivity::failed(provider, &anyhow::anyhow!("offline"), cx);
            assert_eq!(
                provider.status(cx).last_failure,
                Some(NativeRuntimeFailure::Connection)
            );
            NativeRuntimeActivity::failed(provider, &acp_thread::AuthRequired::new().into(), cx);
            assert_eq!(
                provider.status(cx).last_failure,
                Some(NativeRuntimeFailure::SignIn)
            );
            NativeRuntimeActivity::signed_in(cx);
            let incompatible =
                anyhow::Error::new(super::super::launch::IncompatibleOpenCode).context("preflight");
            NativeRuntimeActivity::failed(NativeProvider::OpenCode, &incompatible, cx);
            assert_eq!(
                NativeProvider::OpenCode.status(cx).last_failure,
                Some(NativeRuntimeFailure::Incompatible)
            );
            assert_eq!(provider.status(cx), NativeRuntimeStatus::default());
        });
    }
}
