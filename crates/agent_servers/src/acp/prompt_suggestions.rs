use super::{ClientContext, ForegroundWork, acp_v2, enqueue_notification};
use acp_thread::PredictionMode;
use agent_client_protocol::{Handled, JsonRpcMessage as _, UntypedMessage};
use futures::channel::mpsc;
use gpui::AsyncApp;
use serde_json::Value;

const MAX_SUGGESTION_BYTES: usize = 1200;

pub(super) fn is_update(params: &Value) -> bool {
    params
        .pointer("/update/sessionUpdate")
        .and_then(Value::as_str)
        == Some("prompt_suggestions_update")
}

// Both protocol versions use the same wire format. Intercept it before the SDK's
// typed handlers, whose parse errors can include the entire notification body.
pub(super) fn route<Connection>(
    message: UntypedMessage,
    connection: Connection,
    dispatch_sender: &mpsc::UnboundedSender<ForegroundWork>,
) -> Handled<(UntypedMessage, Connection)> {
    if !acp_v2::UpdateSessionNotification::matches_method(message.method())
        || !is_update(message.params())
    {
        return Handled::No {
            message: (message, connection),
            retry: false,
        };
    }

    if let Some(session_id) = message.params().get("sessionId").and_then(Value::as_str) {
        let text = message
            .params()
            .get("update")
            .and_then(first_text_suggestion);
        enqueue_notification(
            dispatch_sender,
            (acp_v2::SessionId::new(session_id), text),
            apply,
        );
    }
    Handled::Yes
}

fn first_text_suggestion(update: &Value) -> Option<String> {
    // Inspect the borrowed wire blocks so an untrusted peer cannot force a second
    // copy of every suggestion, including large embedded resources.
    update
        .get("suggestions")?
        .as_array()?
        .iter()
        .find_map(|suggestion| {
            let mut text = String::new();
            for block in suggestion.get("prompt")?.as_array()? {
                // Dropping one block could change the meaning of a mixed prompt.
                if block.get("type")?.as_str()? != "text" {
                    return None;
                }
                let part = block.get("text")?.as_str()?;
                if part.len() > MAX_SUGGESTION_BYTES - text.len() {
                    return None;
                }
                text.push_str(part);
            }
            (!text.trim().is_empty()).then_some(text)
        })
}

fn apply(
    (session_id, text): (acp_v2::SessionId, Option<String>),
    cx: &mut AsyncApp,
    context: &ClientContext,
) {
    // Never stage an offer for a future session owner, even during creation.
    let thread = {
        let sessions = context.sessions.borrow();
        let Some(session) = sessions.get(&session_id) else {
            return;
        };
        if session.subagent_root.is_some() || session.is_replaying(&session_id) {
            return;
        }
        session.thread.upgrade()
    };
    let Some(thread) = thread else {
        return;
    };
    thread.update(cx, |thread, cx| {
        let connection = thread.connection();
        if thread.session_id() == &session_id
            && connection.prediction_mode(&session_id) == PredictionMode::Acp
            && acp_thread::acp_prompt_suggestions_enabled(connection.agent_id().as_ref(), cx)
            && let Some(submission) = thread.latest_submission_id()
        {
            thread.publish_prompt_suggestion(submission, text, cx);
        }
    });
}

#[cfg(test)]
pub(super) fn set_enabled(enabled: bool, cx: &mut gpui::App) {
    use gpui::UpdateGlobal as _;
    settings::SettingsStore::update_global(cx, |store, cx| {
        store.update_user_settings(cx, |settings| {
            settings
                .agent
                .get_or_insert_default()
                .prompt_predictions
                .get_or_insert_default()
                .enabled = Some(enabled);
        });
    });
}

#[cfg(test)]
pub(super) fn observe(
    thread: &gpui::Entity<acp_thread::AcpThread>,
    cx: &mut gpui::TestAppContext,
) -> (
    gpui::Subscription,
    async_channel::Receiver<(acp_thread::SubmissionId, Option<String>)>,
) {
    let (sender, receiver) = async_channel::unbounded();
    let subscription = cx.update(|cx| {
        cx.subscribe(
            thread,
            move |_, update: &acp_thread::PromptSuggestionUpdate, _| {
                sender
                    .try_send((update.submission, update.text.clone()))
                    .expect("suggestion listener");
            },
        )
    });
    (subscription, receiver)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn prompt_suggestions_skip_oversized_candidates_without_splitting_unicode() {
        let boundary = "测".repeat(MAX_SUGGESTION_BYTES / 3);
        let update = json!({"suggestions": [
            {"prompt": [{"type": "text", "text": boundary}, {"type": "text", "text": "!"}]},
            {"prompt": [{"type": "text", "text": "Next"}]}
        ]});
        assert_eq!(first_text_suggestion(&update).as_deref(), Some("Next"));
        let update = json!({"suggestions": [{"prompt": [{"type": "text", "text": boundary}]}]});
        assert_eq!(first_text_suggestion(&update), Some(boundary));
    }

    #[test]
    fn prompt_suggestions_only_offer_complete_text_in_rank_order() {
        let unusable = json!([
            {"prompt": []},
            {"prompt": [{"type": "text", "text": "   "}]},
            {"prompt": [{"type": "text", "text": "Partial"}, {"type": "image", "data": "QQ==", "mimeType": "image/png"}]},
            {"prompt": [{"type": "text", "text": "Partial"}, {"type": "resource_link", "uri": "file:///sample", "name": "sample"}]},
            {"prompt": [{"type": "text", "text": "Partial"}, {"type": "other"}]},
            {"prompt": [{"type": "text", "text": "Partial"}, {"type": "text", "text": 1}]}
        ]);
        let mut update = json!({"suggestions": unusable});
        assert!(first_text_suggestion(&update).is_none());
        let suggestions = update
            .get_mut("suggestions")
            .and_then(Value::as_array_mut)
            .expect("array");
        suggestions.push(json!({"prompt": [{"type": "text", "text": "Run "}, {"type": "text", "text": "tests"}]}));
        suggestions.push(json!({"prompt": [{"type": "text", "text": "Second"}]}));
        assert_eq!(first_text_suggestion(&update).as_deref(), Some("Run tests"));
        assert!(first_text_suggestion(&json!({"suggestions": []})).is_none());
        assert!(first_text_suggestion(&json!({"suggestions": null})).is_none());
    }
}
