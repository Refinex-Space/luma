use super::{
    acp, codex_model_selection, codex_resume_models, find_option_name, restore_codex_model,
};
use crate::thread_metadata_store::ThreadId;
use acp_thread::{AcpThread, AgentDescriptionFormat, AgentSessionConfigOptions, ThreadStatus};
use db::kvp::KeyValueStore;
use futures::{FutureExt as _, channel::oneshot, future::Shared};
use gpui::{App, AsyncApp, Entity, FutureExt as _, Task, TaskExt as _, WeakEntity};
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    time::Duration,
};

use util::ResultExt as _;

type Change = Shared<oneshot::Receiver<bool>>;

const NAMESPACE: &str = "codex_session_selection";

#[derive(serde::Serialize, serde::Deserialize, Clone, PartialEq)]
struct Selection {
    model: String,
    effort: Option<String>,
}

fn effort_option(
    options: &[acp::SessionConfigOption],
) -> Option<(&acp::SessionConfigId, &acp::SessionConfigSelect)> {
    options.iter().find_map(|option| {
        if option.category == Some(acp::SessionConfigOptionCategory::ThoughtLevel)
            && matches!(option.config_id.0.as_ref(), "reasoning_effort" | "effort")
            && let acp::SessionConfigKind::Select(select) = &option.kind
        {
            Some((&option.config_id, select))
        } else {
            None
        }
    })
}

impl Selection {
    fn current(options: &[acp::SessionConfigOption]) -> Option<Self> {
        let selected = |select: &acp::SessionConfigSelect| {
            find_option_name(&select.options, &select.current_value)?;
            Some(select.current_value.0.to_string())
        };
        let model = selected(codex_model_selection(options)?)?;
        if model == "provider-default" {
            return None;
        }
        let effort = effort_option(options).and_then(|(_, select)| selected(select));
        Some(Self { model, effort })
    }

    fn read(id: ThreadId, cx: &App) -> Option<Self> {
        let json = KeyValueStore::global(cx)
            .scoped(NAMESPACE)
            .read(&id.to_key_string())
            .log_err()??;
        serde_json::from_str(&json).log_err()
    }

    fn save(&self, id: ThreadId, cx: &mut App) {
        let Some(json) = serde_json::to_string(self).log_err() else {
            return;
        };
        let store = KeyValueStore::global(cx);
        cx.spawn(async move |_| {
            store
                .scoped(NAMESPACE)
                .write(id.to_key_string(), json)
                .await
        })
        .detach_and_log_err(cx);
    }
}

pub(crate) fn forget(id: ThreadId, cx: &mut App) {
    let store = KeyValueStore::global(cx);
    cx.spawn(async move |_| store.scoped(NAMESPACE).delete(id.to_key_string()).await)
        .detach_and_log_err(cx);
}

// ThreadId is the stable local history key, including when an ACP adapter
// reuses a session identifier in a different workspace.
pub(crate) struct CodexSession {
    id: ThreadId,
    thread: WeakEntity<AcpThread>,
    config: Rc<dyn AgentSessionConfigOptions>,
    saved: Option<Selection>,
    resuming: Cell<bool>,
    attempted: Cell<bool>,
    pending: RefCell<Option<Change>>,
}

impl CodexSession {
    pub(crate) fn new(
        id: ThreadId,
        thread: &Entity<AcpThread>,
        resuming: bool,
        cx: &App,
    ) -> Option<Rc<Self>> {
        let state = thread.read(cx);
        let connection = state.connection();
        let agent = connection.agent_id();
        // The App Server restores its own settings. Reapplying a cached picker choice
        // here could undo a downgrade or select a paid tier after an account change.
        if state.parent_session_id().is_some()
            || agent_servers::NativeCatalog::for_thread(thread, cx).is_some()
            || (agent.as_ref() != agent_servers::CODEX_ID
                && agent != agent_servers::NativeProvider::Codex.id())
        {
            return None;
        }
        let config = connection.session_config_options(state.session_id(), cx)?;
        if config.is_read_only() {
            return None;
        }
        Some(Rc::new(Self {
            id,
            thread: thread.downgrade(),
            config,
            saved: resuming.then(|| Selection::read(id, cx)).flatten(),
            resuming: Cell::new(resuming),
            attempted: Cell::new(false),
            pending: RefCell::default(),
        }))
    }

    pub(crate) fn owns(&self, thread: &Entity<AcpThread>) -> bool {
        self.thread.entity_id() == thread.entity_id()
    }

    pub(crate) fn submitted(&self, cx: &mut App) {
        self.resuming.set(false);
        if let Some(current) = Selection::current(&self.config_options()) {
            current.save(self.id, cx);
        }
    }

    fn can_restore(&self, cx: &App) -> bool {
        self.resuming.get()
            && !self.is_read_only()
            && self.thread.upgrade().is_some_and(|thread| {
                let state = thread.read(cx);
                state.parent_session_id().is_none()
                    && state.status() == ThreadStatus::Idle
                    && !state.is_observation_closed()
                    && !state.has_unsettled_submissions()
                    && !state.is_waiting_for_confirmation()
            })
    }

    pub(crate) fn pending_change(&self) -> Option<Change> {
        self.pending
            .borrow()
            .clone()
            .filter(|change| change.clone().now_or_never().is_none())
    }

    fn track(&self, cx: &mut App, task: Task<bool>) -> Task<()> {
        let (done, pending) = oneshot::channel();
        self.pending.replace(Some(pending.shared()));
        cx.spawn(async move |_| {
            if done.send(task.await).is_err() {
                log::trace!("Codex session closed during restore");
            }
        })
    }

    pub(crate) fn restore(self: &Rc<Self>, cx: &mut App) -> Option<Task<()>> {
        if !self.can_restore(cx) || self.pending_change().is_some() {
            return None;
        }
        let thread = self.thread.upgrade()?;
        let agent = thread.read(cx).connection().agent_id();
        let options = self.config_options();
        let current = codex_model_selection(&options)?;
        if agent.as_ref() == agent_servers::CODEX_ID {
            self.dismiss_restored(current.current_value.0.as_ref(), cx);
        }
        if self.attempted.get() {
            return None;
        }
        let session = self.clone();
        let task = if let Some(saved) = &self.saved {
            if Selection::current(&options).as_ref() == Some(saved) {
                return None;
            }
            let saved = saved.clone();
            cx.spawn(async move |cx| {
                let executor = cx.background_executor().clone();
                let restored = session.apply(&saved, cx)
                    .with_timeout(Duration::from_secs(5), &executor)
                    .await;
                cx.update(|cx| {
                    if !session.can_restore(cx) {
                        return;
                    }
                    if matches!(restored, Ok(Some(()))) {
                        if agent.as_ref() == agent_servers::CODEX_ID {
                            session.dismiss_restored(&saved.model, cx);
                        }
                    } else if let Some(thread) = session.thread.upgrade() {
                        thread.update(cx, |thread, cx| {
                            let title = ui::t("Codex could not restore the saved model or reasoning effort. Check the current selection before sending.");
                            thread.push_notice(acp::Notice::new(acp::NoticeSeverity::Warning, title), cx);
                        });
                    }
                });
                matches!(restored, Ok(Some(())))
            })
        } else {
            let notices = thread.read(cx).notices().to_vec();
            let restore = restore_codex_model(agent.as_ref(), &notices, self.config.as_ref(), cx)?;
            cx.spawn(async move |cx| {
                if let Ok(Some(id)) = restore
                    .with_timeout(Duration::from_secs(5), cx.background_executor())
                    .await
                {
                    cx.update(|cx| {
                        if session.can_restore(cx)
                            && let Some(thread) = session.thread.upgrade()
                        {
                            thread.update(cx, |thread, cx| thread.dismiss_notice(id, cx));
                        }
                    });
                    true
                } else {
                    false
                }
            })
        };
        self.attempted.set(true);
        Some(self.track(cx, task))
    }

    async fn apply(&self, saved: &Selection, cx: &mut AsyncApp) -> Option<()> {
        let options = self.config_options();
        let current = codex_model_selection(&options)?;
        let model = acp::SessionConfigValueId::new(saved.model.clone());
        if current.current_value != model {
            // The native adapter clears Fast on model changes. Never silently
            // change the service tier or opt back into a paid one.
            if options.iter().any(|option| {
                option.config_id.0.as_ref() == "fast"
                    && option.category == Some(acp::SessionConfigOptionCategory::Speed)
                    && matches!(&option.kind, acp::SessionConfigKind::Boolean(fast) if fast.current_value)
            }) {
                return None;
            }
            find_option_name(&current.options, &model)?;
            let updated = self.select("model".into(), model.clone(), cx).await?;
            if codex_model_selection(&updated)?.current_value != model {
                return None;
            }
        }

        // Changing models can replace the effort choices and reset the selection.
        let options = self.config_options();
        if codex_model_selection(&options)?.current_value != model {
            return None;
        }
        let Some(effort) = &saved.effort else {
            return Some(());
        };
        let (id, select) = effort_option(&options)?;
        let effort = acp::SessionConfigValueId::new(effort.clone());
        find_option_name(&select.options, &effort)?;
        if select.current_value != effort {
            let updated = self.select(id.clone(), effort, cx).await?;
            if Selection::current(&updated).as_ref() != Some(saved) {
                return None;
            }
        }
        (Selection::current(&self.config_options()).as_ref() == Some(saved)).then_some(())
    }

    async fn select(
        &self,
        id: acp::SessionConfigId,
        value: acp::SessionConfigValueId,
        cx: &mut AsyncApp,
    ) -> Option<Vec<acp::SessionConfigOption>> {
        cx.update(|cx| {
            self.can_restore(cx).then(|| {
                self.config
                    .set_config_option(id, acp::SessionConfigOptionValue::id(value), cx)
            })
        })?
        .await
        .ok()
    }

    fn dismiss_restored(&self, model: &str, cx: &mut App) {
        if let Some(thread) = self.thread.upgrade() {
            thread.update(cx, |thread, cx| {
                let notices = thread.notices().to_vec();
                for (id, notice) in notices {
                    if codex_resume_models(&notice).is_some_and(|(original, _)| original == model) {
                        thread.dismiss_notice(id, cx);
                    }
                }
            });
        }
    }
}

impl AgentSessionConfigOptions for CodexSession {
    fn config_options(&self) -> Vec<acp::SessionConfigOption> {
        self.config.config_options()
    }

    fn description_format(&self) -> AgentDescriptionFormat {
        self.config.description_format()
    }

    fn is_read_only(&self) -> bool {
        self.config.is_read_only()
    }

    fn watch(&self, cx: &mut App) -> Option<watch::Receiver<()>> {
        self.config.watch(cx)
    }

    fn set_config_option(
        &self,
        id: acp::SessionConfigId,
        value: acp::SessionConfigOptionValue,
        cx: &mut App,
    ) -> Task<anyhow::Result<Vec<acp::SessionConfigOption>>> {
        if !matches!(id.0.as_ref(), "model" | "effort" | "reasoning_effort") {
            return self.config.set_config_option(id, value, cx);
        }

        // ACP replies replace the entire option list. Wait for any already
        // dispatched restore before sending the user's choice, even for v1.
        self.resuming.set(false);
        let (done, pending) = oneshot::channel();
        let previous = self.pending.replace(Some(pending.shared()));
        let config = self.config.clone();
        let thread_id = self.id;
        let thread = self.thread.clone();
        cx.spawn(async move |cx| {
            if let Some(previous) = previous {
                previous.await.log_err();
            }
            anyhow::ensure!(
                thread.upgrade().is_some() && !config.is_read_only(),
                "Session is no longer editable"
            );
            let expected = match &value {
                acp::SessionConfigOptionValue::Id { value } => Some(value.clone()),
                _ => None,
            };
            let changed_id = id.clone();
            let result = cx
                .update(|cx| config.set_config_option(id, value, cx))
                .await;
            let confirmed = result.as_ref().is_ok_and(|updated| {
                updated.iter().any(|option| {
                    option.config_id == changed_id
                        && matches!(&option.kind, acp::SessionConfigKind::Select(select) if Some(&select.current_value) == expected.as_ref())
                })
            });
            if let Ok(updated) = &result
                && let Some(selection) = Selection::current(updated)
            {
                cx.update(|cx| selection.save(thread_id, cx));
            }
            if done.send(confirmed).is_err() {
                log::trace!("Codex session closed during selection");
            }
            result
        })
    }
}
