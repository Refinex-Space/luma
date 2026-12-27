use super::*;
use collections::{HashMap, IndexMap};
use language_model::LanguageModelToolResultContent;
use serde::{Deserialize, de::IgnoredAny};
use serde_json::value::RawValue;

#[derive(Clone, Default)]
pub struct DbThread {
    pub title: SharedString,
    pub updated_at: DateTime<Utc>,
    pub parent_session_id: Option<acp::SessionId>,
    pub messages: Vec<HistoryMessage>,
    pub draft_prompt: Option<Vec<acp::ContentBlock>>,
    pub work_plan: Option<HistoryPlan>,
}

#[derive(Clone)]
pub struct HistoryMessage {
    pub role: HistoryRole,
    pub sent_at: Option<DateTime<Utc>>,
    pub text: String,
    pub attachments: Vec<HistoryAttachment>,
}

#[derive(Clone)]
pub enum HistoryRole {
    User,
    Assistant,
    Tool { name: String, is_error: bool },
}

#[derive(Clone)]
pub enum HistoryAttachment {
    Text { name: String, content: String },
    Png(SharedString),
}

#[derive(Clone, Deserialize)]
pub struct HistoryPlan {
    pub objective: String,
    pub steps: Vec<String>,
    #[serde(default)]
    pub progress: Vec<HistoryProgress>,
}

#[derive(Clone, Deserialize)]
pub struct HistoryProgress {
    #[serde(default)]
    pub dependencies: Vec<usize>,
    #[serde(default)]
    pub attempts: Vec<HistoryAttempt>,
    pub remaining: Option<String>,
}

#[derive(Clone, Deserialize)]
pub struct HistoryAttempt {
    pub state: String,
    pub evidence: Option<String>,
}

#[derive(Deserialize)]
struct Envelope<'a> {
    version: Option<String>,
    title: Option<SharedString>,
    summary: Option<SharedString>,
    updated_at: DateTime<Utc>,
    #[serde(borrow)]
    messages: &'a RawValue,
    subagent_context: Option<Parent>,
    draft_prompt: Option<Vec<acp::ContentBlock>>,
    work_plan: Option<HistoryPlan>,
}

#[derive(Deserialize)]
struct Parent {
    parent_thread_id: acp::SessionId,
}

#[derive(Deserialize)]
enum SavedMessage {
    User(Message),
    Agent(Message),
    Resume,
    Compaction(IgnoredAny),
}

#[derive(Deserialize)]
struct Message {
    content: Vec<Content>,
    sent_at: Option<DateTime<Utc>>,
    #[serde(default)]
    tool_results: IndexMap<String, ToolResult>,
}

#[derive(Deserialize)]
enum Content {
    Text(String),
    Image {
        source: SharedString,
    },
    Mention {
        uri: acp_thread::MentionUri,
        content: String,
    },
    Thinking(IgnoredAny),
    RedactedThinking(IgnoredAny),
    ToolUse(IgnoredAny),
}

#[derive(Deserialize)]
struct LegacyMessage {
    role: String,
    text: Option<String>,
    #[serde(default)]
    segments: Vec<Segment>,
    #[serde(default)]
    tool_uses: Vec<ToolName>,
    #[serde(default)]
    tool_results: Vec<ToolResult>,
    #[serde(default)]
    is_hidden: bool,
    context: Option<String>,
}

#[derive(Deserialize)]
struct ToolName {
    id: String,
    name: String,
}

#[derive(Deserialize)]
#[serde(tag = "type")]
enum Segment {
    #[serde(rename = "text")]
    Text { text: String },
    #[serde(other)]
    Hidden,
}

#[derive(Deserialize)]
struct ToolResult {
    tool_name: Option<String>,
    tool_use_id: Option<String>,
    #[serde(default)]
    is_error: bool,
    content: ToolContent,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum ToolContent {
    Parts(Vec<LanguageModelToolResultContent>),
    Single(LanguageModelToolResultContent),
}

impl ToolResult {
    fn display(self, names: &HashMap<String, String>) -> HistoryMessage {
        let name = self
            .tool_name
            .or_else(|| self.tool_use_id.and_then(|id| names.get(&id).cloned()))
            .unwrap_or_default();
        let mut message = HistoryMessage {
            role: HistoryRole::Tool {
                name,
                is_error: self.is_error,
            },
            sent_at: None,
            text: String::new(),
            attachments: Vec::new(),
        };
        let parts = match self.content {
            ToolContent::Parts(parts) => parts,
            ToolContent::Single(part) => vec![part],
        };
        for part in parts {
            match part {
                LanguageModelToolResultContent::Text(text) => message.text.push_str(&text),
                LanguageModelToolResultContent::Image(image) => message
                    .attachments
                    .push(HistoryAttachment::Png(image.source)),
            }
        }
        message
    }
}

impl DbThread {
    pub fn handoff_text(&self) -> String {
        let text = self
            .messages
            .iter()
            .filter(|message| matches!(message.role, HistoryRole::User | HistoryRole::Assistant))
            .map(|message| message.text.as_str())
            .filter(|text| !text.trim().is_empty())
            .collect::<Vec<_>>()
            .join("\n\n");
        if is_sensitive(&text) || is_context_text(&text) || text.contains('\0') {
            return String::new();
        }
        text
    }

    pub fn from_json(data: &[u8]) -> Result<Self> {
        Self::parse(data, false).map_err(|_| anyhow::anyhow!("Could not decode stored history"))
    }

    pub fn from_shared_bytes(data: &[u8]) -> Result<Self> {
        let json = decode_zstd(data, MAX_HISTORY_BYTES)?;
        Self::parse(&json, true).map_err(|_| anyhow::anyhow!("Could not decode shared history"))
    }

    fn parse(data: &[u8], shared: bool) -> Result<Self> {
        ensure!(
            data.len() <= MAX_HISTORY_BYTES,
            "History exceeds preview limit"
        );
        let saved: Envelope = serde_json::from_slice(data)?;
        let (title, messages) = match (shared, saved.version.as_deref()) {
            (false, Some("0.3.0")) | (true, Some("1.0.0")) => {
                let title = saved.title.context("Missing title")?;
                let title = if shared {
                    format!("🔗 {title}").into()
                } else {
                    title
                };
                (
                    title,
                    project_messages(serde_json::from_str(saved.messages.get())?),
                )
            }
            (false, None | Some("0.1.0" | "0.2.0")) => (
                saved.summary.context("Missing summary")?,
                project_legacy(serde_json::from_str(saved.messages.get())?),
            ),
            _ => anyhow::bail!("Unknown history version"),
        };
        let mut plan = saved.work_plan;
        if let Some(plan) = &mut plan {
            for progress in &mut plan.progress {
                for attempt in &mut progress.attempts {
                    if attempt.state == "Running"
                        || (attempt.state == "Verified"
                            && attempt
                                .evidence
                                .as_deref()
                                .is_none_or(|text| text.trim().is_empty()))
                    {
                        attempt.state = "Unknown".into();
                    }
                }
            }
        }
        Ok(Self {
            title,
            updated_at: saved.updated_at,
            messages,
            parent_session_id: saved.subagent_context.map(|parent| parent.parent_thread_id),
            draft_prompt: saved.draft_prompt,
            work_plan: plan,
        })
    }
}

fn project_messages(messages: Vec<SavedMessage>) -> Vec<HistoryMessage> {
    let mut visible = Vec::new();
    let names = HashMap::default();
    for message in messages {
        let (role, message) = match message {
            SavedMessage::User(message) => (HistoryRole::User, message),
            SavedMessage::Agent(message) => (HistoryRole::Assistant, message),
            SavedMessage::Resume | SavedMessage::Compaction(_) => continue,
        };
        let mut fragments = Vec::new();
        let mut attachments = Vec::new();
        for part in message.content {
            match part {
                Content::Text(fragment) => fragments.push(fragment),
                Content::Image { source } => attachments.push(HistoryAttachment::Png(source)),
                Content::Mention { uri, content } => attachments.push(HistoryAttachment::Text {
                    name: uri.name(),
                    content,
                }),
                Content::Thinking(_) | Content::RedactedThinking(_) | Content::ToolUse(_) => {}
            }
        }
        let text = project_text(fragments, &mut attachments);
        // Keep attachment-only user turns as boundaries so a handoff cannot
        // accidentally pick up an older question and a different answer.
        if matches!(role, HistoryRole::User) || !text.is_empty() || !attachments.is_empty() {
            visible.push(HistoryMessage {
                role,
                sent_at: message.sent_at,
                text,
                attachments,
            });
        }
        visible.extend(
            message
                .tool_results
                .into_values()
                .map(|result| result.display(&names)),
        );
    }
    visible
}

fn project_text(fragments: Vec<String>, attachments: &mut Vec<HistoryAttachment>) -> String {
    if fragments.len() > 1 {
        let joined = fragments.concat();
        // A credential can straddle the very boundary at which an old
        // attachment became plain text. Keep it together for redaction.
        if is_sensitive(&joined) {
            return joined;
        }
    }
    let mut text = String::new();
    let mut incomplete = false;
    for fragment in fragments {
        if incomplete || is_context_text(&fragment) {
            let block = fragment.trim();
            // An intact skill invocation was a separate leading block,
            // followed by the user's own words. Open-ended snapshots and
            // malformed envelopes have no reliable end delimiter.
            let complete = (block.starts_with("<skill_content")
                && block.ends_with("</skill_content>"))
                || (block.starts_with('[') && block.contains("](") && block.ends_with(')'))
                || (block.starts_with("```") && block.ends_with("```"));
            incomplete |= !complete;
            attachments.push(HistoryAttachment::Text {
                name: String::new(),
                content: fragment,
            });
        } else {
            text.push_str(&fragment);
        }
    }
    // A marker may straddle two stored blocks. Never guess which suffix
    // was typed by the user when the original boundaries are gone.
    if is_context_text(&text) {
        attachments.push(HistoryAttachment::Text {
            name: String::new(),
            content: std::mem::take(&mut text),
        });
    }
    text
}

pub fn draft_handoff_text(fragments: Vec<String>) -> String {
    let text = project_text(fragments, &mut Vec::new());
    if is_sensitive(&text) || is_context_text(&text) || text.contains('\0') {
        return String::new();
    }
    text
}

fn project_legacy(messages: Vec<LegacyMessage>) -> Vec<HistoryMessage> {
    let mut visible = Vec::new();
    let mut names = HashMap::default();
    for message in messages {
        if message.is_hidden {
            continue;
        }
        let role = match message.role.as_str() {
            "user" => HistoryRole::User,
            "assistant" => HistoryRole::Assistant,
            _ => continue,
        };
        let mut fragments = message.text.into_iter().collect::<Vec<_>>();
        for segment in message.segments {
            if let Segment::Text { text: fragment } = segment {
                fragments.push(fragment);
            }
        }
        let mut attachments = Vec::new();
        let text = project_text(fragments, &mut attachments);
        if matches!(role, HistoryRole::User)
            && let Some(content) = message.context.filter(|value| !value.is_empty())
        {
            attachments.push(HistoryAttachment::Text {
                name: String::new(),
                content,
            });
        }
        // 0.1.0 stored tool results in a synthetic user row immediately
        // after the assistant, rather than in the assistant row itself.
        if !text.is_empty() || !attachments.is_empty() {
            visible.push(HistoryMessage {
                role,
                sent_at: None,
                text,
                attachments,
            });
        }
        names.extend(
            message
                .tool_uses
                .into_iter()
                .map(|tool| (tool.id, tool.name)),
        );
        visible.extend(
            message
                .tool_results
                .into_iter()
                .map(|result| result.display(&names)),
        );
    }
    visible
}
