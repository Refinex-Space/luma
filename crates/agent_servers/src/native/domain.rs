pub(super) use super::catalog::{Config, Input, NativeCommand, SessionInfo};
use super::{NativeProvider, media::Blocks};
use acp_thread::{AcpThread, TokenUsage};
use agent_client_protocol::{v1::schema as v1, v2::schema as acp};
use anyhow::Result;
use gpui::Context;
use serde::Deserialize;
use serde_json::Value;

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub(super) enum Event {
    #[serde(skip)]
    Refresh,
    #[serde(skip)]
    PlanBody {
        id: String,
        text: String,
    },
    #[serde(skip)]
    Message {
        id: String,
        user: bool,
        content: Blocks,
    },
    Text {
        text: String,
        id: Option<String>,
    },
    Thought {
        text: String,
        id: Option<String>,
    },
    User {
        text: String,
        id: Option<String>,
    },
    Snapshot {
        id: String,
        text: String,
        thought: bool,
    },
    #[serde(skip)]
    TurnPlan {
        steps: Vec<(String, String)>,
    },
    ToolDelta {
        id: String,
        text: String,
    },
    Tool {
        id: String,
        title: String,
        kind: String,
        status: String,
        #[serde(skip)]
        input: Option<Value>,
        output: Option<String>,
        path: Option<String>,
        #[serde(skip)]
        additional_paths: Vec<String>,
        #[serde(skip)]
        media: Blocks,
    },
    Usage {
        used: u64,
        total: Option<u64>,
        input: Option<u64>,
        output: Option<u64>,
    },
    Compaction {
        text: String,
    },
    Extension {
        title: String,
    },
    Raw,
}

pub(super) const TURN_PLAN: &str = "native-turn";

// History returns user input flattened together with embedded context.
// Preserve that provenance so a handoff cannot silently copy the combined text.
fn replayed_user(id: String, content: Vec<acp::ContentBlock>) -> acp::UserMessage {
    acp::UserMessage::new(id)
        .content(content)
        .meta(acp::Meta::from_iter([(
            "luma.dev/replayed-input".to_owned(),
            Value::Bool(true),
        )]))
}

impl Event {
    pub fn apply(self, thread: &mut AcpThread, cx: &mut Context<AcpThread>) -> Result<()> {
        let chunk = |text: String, id: Option<String>| {
            v1::ContentChunk::new(text.into()).message_id(id.map(v1::MessageId::new))
        };
        let update = match self {
            Self::Refresh => {
                cx.notify();
                return Ok(());
            }
            Self::PlanBody { id, text } => {
                thread.upsert_plan_markdown(
                    acp::PlanMarkdown::new(format!("plan:{id}"), text),
                    None,
                    cx,
                );
                return Ok(());
            }
            Self::User { text, id: Some(id) } => {
                return thread.upsert_user_message(replayed_user(id, vec![text.into()]), cx);
            }
            Self::Message { id, user, content } => {
                return if user {
                    thread.upsert_user_message(replayed_user(id, content.0), cx)
                } else {
                    thread
                        .upsert_assistant_message(acp::AgentMessage::new(id).content(content.0), cx)
                };
            }
            Self::Snapshot { id, text, thought } => {
                let content = vec![acp::ContentBlock::Text(acp::TextContent::new(text))];
                return if thought {
                    thread.upsert_thought(acp::AgentThought::new(id).content(content), cx)
                } else {
                    thread.upsert_assistant_message(acp::AgentMessage::new(id).content(content), cx)
                };
            }
            Self::Text { text, id: Some(id) } => {
                return thread.append_message_chunk(
                    acp_thread::MessageKind::Assistant,
                    acp::ContentChunk::new(text.into(), id),
                    cx,
                );
            }
            Self::Thought { text, id: Some(id) } => {
                return thread.append_message_chunk(
                    acp_thread::MessageKind::Thought,
                    acp::ContentChunk::new(text.into(), id),
                    cx,
                );
            }
            Self::Text { text, id } => v1::SessionUpdate::AgentMessageChunk(chunk(text, id)),
            Self::Thought { text, id } => v1::SessionUpdate::AgentThoughtChunk(chunk(text, id)),
            Self::User { text, id } => v1::SessionUpdate::UserMessageChunk(chunk(text, id)),
            Self::TurnPlan { steps } => {
                let entries = steps
                    .into_iter()
                    .map(|(step, status)| {
                        let status = match status.as_str() {
                            "pending" => acp::PlanEntryStatus::Pending,
                            "inProgress" => acp::PlanEntryStatus::InProgress,
                            "completed" => acp::PlanEntryStatus::Completed,
                            _ => acp::PlanEntryStatus::Other(status),
                        };
                        acp::PlanEntry::new(step, acp::PlanEntryPriority::Medium, status)
                    })
                    .collect();
                thread.upsert_plan_items(acp::PlanItems::new(TURN_PLAN, entries), None, cx);
                return Ok(());
            }
            Self::ToolDelta { id, text } => {
                let block = acp::ContentBlock::Text(acp::TextContent::new(text));
                let chunk = acp::ToolCallContentChunk::new(
                    id,
                    acp::ToolCallContent::Content(Box::new(acp::Content::new(block))),
                );
                return thread.append_tool_call_content_chunk(chunk, cx);
            }
            Self::Tool {
                id,
                title,
                kind,
                status,
                input,
                output,
                path,
                additional_paths,
                media,
            } => {
                let kind = match kind.as_str() {
                    "execute" => acp::ToolKind::Execute,
                    "edit" => acp::ToolKind::Edit,
                    "read" => acp::ToolKind::Read,
                    "search" => acp::ToolKind::Search,
                    _ => acp::ToolKind::Other,
                };
                let status = match status.as_str() {
                    "running" => acp::ToolCallStatus::InProgress,
                    "completed" => acp::ToolCallStatus::Completed,
                    "cancelled" | "declined" => acp::ToolCallStatus::Cancelled,
                    _ => acp::ToolCallStatus::Failed,
                };
                let has_locations = path.is_some() || kind == acp::ToolKind::Edit;
                let mut tool = acp::ToolCallUpdate::new(id)
                    .title(title)
                    .kind(kind)
                    .status(status);
                if let Some(input) = input {
                    tool = tool.raw_input(input);
                }
                let replace_output = output.is_some();
                let content = output
                    .filter(|text| !text.is_empty())
                    .map(acp::ContentBlock::from)
                    .into_iter()
                    .chain(media.0)
                    .map(|block| acp::ToolCallContent::Content(Box::new(acp::Content::new(block))))
                    .collect::<Vec<_>>();
                if replace_output || !content.is_empty() {
                    tool = tool.content(content);
                }
                if has_locations {
                    // Even the first absolute location would eagerly open a buffer during
                    // replay. Only the UI can resolve these relative hints on explicit click.
                    let root = match thread.work_dirs().map(|dirs| dirs.paths()) {
                        Some([root]) => Some(root.as_path()),
                        _ => None,
                    };
                    let locations = path
                        .into_iter()
                        .chain(additional_paths)
                        .filter_map(|target| {
                            let relative =
                                crate::session::relative_tool_path(target.as_ref(), root)?;
                            Some(acp::ToolCallLocation::new(relative))
                        })
                        .collect::<Vec<_>>();
                    tool = tool.locations(locations);
                }
                return thread.upsert_local_tool_call(tool, cx);
            }
            Self::Usage {
                used,
                total,
                input,
                output,
            } => {
                thread.update_usage_snapshot(
                    TokenUsage {
                        used_tokens: Some(used),
                        max_tokens: total,
                        input_tokens: input.unwrap_or_default(),
                        output_tokens: output.unwrap_or_default(),
                        ..Default::default()
                    },
                    cx,
                );
                return Ok(());
            }
            Self::Compaction { text } => {
                let mut update = acp::CompactionUpdate::new(uuid::Uuid::new_v4().to_string())
                    .status(acp::CompactionStatus::Completed);
                if !text.is_empty() {
                    update =
                        update.summary(vec![acp::ContentBlock::Text(acp::TextContent::new(text))]);
                }
                thread.upsert_context_compaction_update(update, cx);
                return Ok(());
            }
            Self::Extension { title } => {
                thread.push_notice(acp::Notice::new(acp::NoticeSeverity::Info, title), cx);
                return Ok(());
            }
            Self::Raw => return Ok(()),
        };
        Ok(thread.handle_session_update(update, cx)?)
    }
}

#[derive(Clone)]
pub(super) struct Journal {
    provider: NativeProvider,
    instance: uuid::Uuid,
    session_id: String,
    events: std::sync::Arc<std::sync::Mutex<Recent>>,
}

#[derive(Default)]
struct Recent {
    sequence: u64,
    bytes: usize,
    events: std::collections::VecDeque<(usize, acp_thread::RuntimeEvent)>,
}

impl Journal {
    #[cfg(test)]
    pub fn new(provider: NativeProvider, session_id: String) -> Self {
        Self::for_instance(provider, session_id, uuid::Uuid::new_v4())
    }

    pub fn for_instance(
        provider: NativeProvider,
        session_id: String,
        instance: uuid::Uuid,
    ) -> Self {
        Self {
            provider,
            session_id,
            instance,
            events: Default::default(),
        }
    }

    pub fn record(&self, turn: Option<&str>, frame: &Value) {
        let mut payload = if matches!(
            self.provider,
            NativeProvider::Claude | NativeProvider::Codex
        ) {
            // Diagnostic consumers need ordering and event class, never the
            // text, arguments, command, device code or model-internal fields.
            let label = |value: &Value| {
                value
                    .as_str()
                    .filter(|name| {
                        name.len() <= 96
                            && name.bytes().all(|byte| {
                                byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b'-' | b'_')
                            })
                    })
                    .map(str::to_owned)
            };
            let method = label(&frame["method"]);
            if method.as_deref() == Some("item/reasoning/textDelta") {
                return;
            }
            let kind = if self.provider == NativeProvider::Claude {
                label(&frame["params"]["type"])
            } else {
                label(&frame["params"]["item"]["type"]).or_else(|| label(&frame["type"]))
            };
            serde_json::json!({"method":method,"type":kind})
        } else {
            frame.clone()
        };
        redact(&mut payload);
        let Ok(serialized) = serde_json::to_vec(&payload) else {
            return;
        };
        let size = serialized.len();
        let mut recent = self
            .events
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        recent.sequence += 1;
        if size > 2 * 1024 * 1024 {
            return;
        }
        let event = acp_thread::RuntimeEvent {
            agent: self.provider.id(),
            instance: self.instance,
            session_id: self.session_id.clone(),
            turn_id: turn.map(str::to_owned),
            sequence: recent.sequence,
            payload: payload.into(),
        };
        recent.bytes += size;
        recent.events.push_back((size, event));
        while recent.events.len() > 512 || recent.bytes > 2 * 1024 * 1024 {
            if let Some((size, _)) = recent.events.pop_front() {
                recent.bytes -= size;
            } else {
                break;
            }
        }
    }

    pub fn snapshot(&self) -> Vec<acp_thread::RuntimeEvent> {
        self.events
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .events
            .iter()
            .map(|(_, event)| event.clone())
            .collect()
    }
}

pub(super) fn redact(value: &mut Value) {
    match value {
        Value::Object(fields) => {
            if matches!(
                fields.get("type").and_then(Value::as_str),
                Some("image" | "imageGeneration" | "inputImage" | "localImage")
            ) {
                for key in [
                    "url",
                    "fileId",
                    "data",
                    "result",
                    "path",
                    "savedPath",
                    "imageUrl",
                ] {
                    fields.remove(key);
                }
            }
            fields.retain(|key, _| {
                let key = key.to_ascii_lowercase().replace(['_', '-'], "");
                !matches!(
                    key.as_str(),
                    "auth"
                        | "authorization"
                        | "authurl"
                        | "apikey"
                        | "headers"
                        | "cookie"
                        | "env"
                        | "password"
                        | "secret"
                        | "credentials"
                        | "account"
                        | "email"
                        | "signature"
                ) && !key.ends_with("token")
            });
            fields.values_mut().for_each(redact);
        }
        Value::Array(values) => values.iter_mut().for_each(redact),
        Value::String(text) if text.starts_with("data:image/") => *value = Value::Null,
        _ => {}
    }
}
