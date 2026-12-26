use super::{
    NativeProvider,
    media::Blocks,
    permissions::{NativePermissionMode, Policy, SessionPermissions},
};
use acp_thread::{AcpThread, AgentSessionConfigOptions, TokenUsage};
use agent_client_protocol::{v1::schema as v1, v2::schema as acp};
use anyhow::{Result, bail, ensure};
use gpui::{App, Context, SharedString, Task};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::cell::{Cell, RefCell};

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Model {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub efforts: Vec<String>,
    pub default_effort: Option<String>,
    #[serde(default)]
    pub fast: bool,
    #[serde(default)]
    pub image: Option<bool>,
}

#[derive(Deserialize)]
pub(super) struct NativeCommand {
    pub name: String,
    pub description: String,
    #[serde(skip)]
    pub codex_skill_path: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct SessionInfo {
    pub session_id: String,
    pub version: String,
    pub capabilities: Vec<String>,
    #[serde(default)]
    pub commands: Vec<NativeCommand>,
    #[serde(default)]
    pub models: Vec<Model>,
    pub model: Option<String>,
    pub effort: Option<String>,
    #[serde(default)]
    pub fast: bool,
    pub plan: Option<String>,
    #[serde(skip)]
    pub permissions: Policy,
    #[serde(default)]
    pub history: Vec<Event>,
}

#[derive(Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
struct Selection {
    model: Option<String>,
    effort: Option<String>,
    fast: bool,
}

pub(super) struct Config {
    provider: NativeProvider,
    info: SessionInfo,
    pub(super) plan: RefCell<Option<String>>,
    pub(super) prediction_submission: Cell<Option<acp_thread::SubmissionId>>,
    pub(super) permissions: SessionPermissions,
    selected: RefCell<Selection>,
    capabilities: RefCell<watch::Sender<acp::PromptCapabilities>>,
}

impl Config {
    pub fn new(provider: NativeProvider, mut info: SessionInfo) -> Self {
        // A bare slash name must resolve to exactly one provider command.
        let mut counts = collections::HashMap::default();
        for command in &info.commands {
            *counts.entry(command.name.clone()).or_insert(0) += 1;
        }
        info.commands.retain(|command| {
            counts.get(&command.name) == Some(&1)
                && !command.name.is_empty()
                && command.name.len() <= 128
                && !matches!(command.name.as_str(), "login" | "logout")
                && command
                    .name
                    .chars()
                    .all(|ch| ch.is_alphanumeric() || matches!(ch, '-' | '_' | ':' | '.'))
        });
        let selected = Selection {
            model: info.model.clone(),
            effort: info.effort.clone(),
            fast: info.fast,
        };
        let config = Self {
            provider,
            plan: RefCell::new(info.plan.take()),
            prediction_submission: Cell::new(None),
            permissions: SessionPermissions::new(info.permissions),
            info,
            selected: RefCell::new(selected),
            capabilities: RefCell::new(watch::channel(acp::PromptCapabilities::new()).0),
        };
        config.refresh();
        config
    }

    pub fn commands(&self) -> Vec<acp::AvailableCommand> {
        self.info
            .commands
            .iter()
            .map(|command| {
                acp::AvailableCommand::Command(
                    acp::Command::new(command.name.clone(), command.description.clone()).input(
                        acp::AvailableCommandInput::Text(acp::TextCommandInput::new("")),
                    ),
                )
            })
            .collect()
    }

    pub fn supports(&self, key: &str) -> bool {
        self.info.capabilities.iter().any(|item| item == key)
    }

    pub fn can_steer(&self) -> bool {
        self.supports("steer")
    }

    fn current(&self) -> Option<&Model> {
        let selected = self.selected.borrow();
        self.info
            .models
            .iter()
            .find(|item| Some(&item.id) == selected.model.as_ref())
    }

    fn image(&self) -> bool {
        self.current()
            .and_then(|model| model.image)
            .unwrap_or_else(|| self.supports("image"))
    }

    fn refresh(&self) {
        let mut caps = acp::PromptCapabilities::new()
            .embedded_context(acp::PromptEmbeddedContextCapabilities::new());
        if self.image() {
            caps = caps.image(acp::PromptImageCapabilities::new());
        }
        // The initial value is set before AcpThread creates its receiver.
        if self.capabilities.borrow_mut().send(caps).is_err() {
            log::trace!("Native prompt capability snapshot has no observer");
        }
    }

    pub fn prompt_capabilities(&self) -> watch::Receiver<acp::PromptCapabilities> {
        self.capabilities.borrow().receiver()
    }

    pub fn summary(&self) -> SharedString {
        let model = self.current();
        let features = [
            (self.supports("model"), ui::t("Model")),
            (
                model.is_some_and(|model| !model.efforts.is_empty()),
                ui::t("Reasoning"),
            ),
            (model.is_some_and(|model| model.fast), ui::t("Fast mode")),
            (self.supports("approval"), ui::t("Approvals")),
            (self.supports("questions"), ui::t("Interactive questions")),
            (self.supports("sandbox"), ui::t("Sandbox")),
            (self.can_steer(), ui::t("Steering")),
            (self.supports("interrupt"), ui::t("Interrupt")),
            (self.supports("resume"), ui::t("Resume")),
            (self.supports("fork"), ui::t("Fork")),
            (self.supports("subagents"), ui::t("Subagents")),
            (self.supports("mcp"), "MCP"),
            (self.supports("skills"), ui::t("Skills")),
            (self.image(), ui::t("Images")),
            (self.supports("terminal"), ui::t("Terminal")),
            (self.supports("files"), ui::t("File changes")),
            (self.supports("compaction"), ui::t("Context compaction")),
            (self.supports("usage"), ui::t("Token usage")),
            (self.supports("extensions"), ui::t("Native extensions")),
        ];
        let mut lines = vec![format!("{} · {}", self.provider.label(), self.info.version)];
        if let Some(plan) = self.plan.borrow().as_deref() {
            lines.push(format!("ChatGPT · {plan}"));
        }
        for (available, heading) in [(true, ui::t("Supported")), (false, ui::t("Unavailable"))] {
            let names = features
                .iter()
                .filter_map(|(enabled, name)| (*enabled == available).then_some(*name))
                .collect::<Vec<_>>();
            if !names.is_empty() {
                lines.push(format!("{heading} · {}", names.join(", ")));
            }
        }
        lines.join("\n").into()
    }

    pub(super) fn set(&self, id: &str, value: acp::SessionConfigOptionValue) -> Result<()> {
        let current = self.current();
        let mut selected = self.selected.borrow_mut();
        match (id, value) {
            ("model", acp::SessionConfigOptionValue::Id { value }) if self.supports("model") => {
                if value.0.as_ref() == "provider-default" && current.is_none() {
                    return Ok(());
                }
                let model = self
                    .info
                    .models
                    .iter()
                    .find(|model| model.id == value.0.as_ref())
                    .ok_or_else(|| anyhow::anyhow!("Unknown native model"))?;
                selected.model = Some(model.id.clone());
                selected.effort = None;
                selected.fast = false;
            }
            ("effort", acp::SessionConfigOptionValue::Id { value }) => {
                if value.0.as_ref() == "provider-default"
                    && current.is_some_and(|model| !model.efforts.is_empty())
                {
                    selected.effort = None;
                    return Ok(());
                }
                let effort = value.0.to_string();
                ensure!(
                    current.is_some_and(|model| model.efforts.contains(&effort)),
                    "Unsupported reasoning effort"
                );
                selected.effort = Some(effort);
            }
            ("fast", acp::SessionConfigOptionValue::Boolean { value })
                if current.is_some_and(|model| model.fast) =>
            {
                selected.fast = value
            }
            _ => bail!("Unsupported native configuration option"),
        }
        drop(selected);
        self.refresh();
        Ok(())
    }
}

impl AgentSessionConfigOptions for Config {
    fn config_options(&self) -> Vec<acp::SessionConfigOption> {
        use acp::{
            SessionConfigOption as OptionSpec, SessionConfigOptionCategory as Category,
            SessionConfigSelectOption as Choice,
        };
        let selected = self.selected.borrow();
        let mut options = Vec::new();
        if self.supports("model") && !self.info.models.is_empty() {
            let mut choices = self
                .info
                .models
                .iter()
                .map(|model| Choice::new(model.id.clone(), model.name.clone()))
                .collect::<Vec<_>>();
            if self.current().is_none() {
                choices.insert(0, Choice::new("provider-default", ui::t("Default")));
            }
            options.push(
                OptionSpec::select(
                    "model",
                    ui::t("Model"),
                    self.current()
                        .map_or("provider-default", |model| model.id.as_str())
                        .to_owned(),
                    choices,
                )
                .category(Category::Model),
            );
        }
        if let Some(model) = self.current() {
            if !model.efforts.is_empty() {
                let mut choices = model
                    .efforts
                    .iter()
                    .map(|effort| Choice::new(effort.clone(), effort.clone()))
                    .collect::<Vec<_>>();
                choices.insert(0, Choice::new("provider-default", ui::t("Default")));
                options.push(
                    OptionSpec::select(
                        "effort",
                        ui::t("Reasoning"),
                        selected
                            .effort
                            .clone()
                            .unwrap_or_else(|| "provider-default".into()),
                        choices,
                    )
                    .category(Category::ThoughtLevel),
                );
            }
            if model.fast {
                options.push(
                    OptionSpec::boolean("fast", ui::t("Fast mode"), selected.fast)
                        .category(Category::Speed),
                );
            }
        }
        options
    }

    fn set_config_option(
        &self,
        id: acp::SessionConfigId,
        value: acp::SessionConfigOptionValue,
        _: &mut App,
    ) -> Task<Result<Vec<acp::SessionConfigOption>>> {
        Task::ready(
            self.set(id.0.as_ref(), value)
                .map(|()| self.config_options()),
        )
    }
}

#[derive(Serialize)]
pub(super) struct Input {
    pub content: Vec<Value>,
    #[serde(skip)]
    pub plain_prompt: bool,
    #[serde(rename = "promptSuggestions", skip_serializing_if = "Option::is_none")]
    pub prompt_suggestions: Option<bool>,
    #[serde(rename = "permissionMode", skip_serializing_if = "Option::is_none")]
    permission_mode: Option<NativePermissionMode>,
    #[serde(flatten)]
    selection: Selection,
}

impl Input {
    pub fn validate(content: &[acp::ContentBlock], config: &Config) -> Result<()> {
        ensure!(!content.is_empty(), "Empty native prompt");
        if config.provider == NativeProvider::Codex
            && let Some(acp::ContentBlock::Text(first)) = content.first()
            && first.text.split_whitespace().next() == Some("/compact")
        {
            ensure!(
                content.len() == 1 && first.text.trim() == "/compact",
                "Codex compaction requires /compact without arguments or attachments"
            );
        }
        for block in content {
            match block {
                acp::ContentBlock::Text(_) | acp::ContentBlock::ResourceLink(_) => {}
                acp::ContentBlock::Resource(resource)
                    if matches!(
                        resource.resource,
                        acp::EmbeddedResourceResource::TextResourceContents(_)
                    ) => {}
                acp::ContentBlock::Image(image)
                    if config.image()
                        && matches!(
                            image.mime_type.0.as_ref(),
                            "image/png" | "image/jpeg" | "image/gif" | "image/webp"
                        ) => {}
                _ => bail!("The selected native model cannot receive this content"),
            }
        }
        Ok(())
    }

    pub fn from_blocks(blocks: &[acp::ContentBlock], config: &Config) -> Result<Self> {
        Self::validate(blocks, config)?;
        let mut content = Vec::with_capacity(blocks.len());
        for block in blocks {
            let text = match block {
                acp::ContentBlock::Text(text) => text.text.clone(),
                acp::ContentBlock::ResourceLink(link) => format!("{} ({})", link.name, link.uri),
                acp::ContentBlock::Resource(resource) => {
                    let acp::EmbeddedResourceResource::TextResourceContents(text) =
                        &resource.resource
                    else {
                        bail!("Unsupported binary resource")
                    };
                    format!("{}\n{}", text.uri, text.text)
                }
                acp::ContentBlock::Image(image) => {
                    content
                        .push(json!({"type":"image","mimeType":image.mime_type,"data":image.data}));
                    continue;
                }
                _ => bail!("Unsupported native content"),
            };
            content.push(json!({"type":"text","text":text}));
        }
        if config.provider == NativeProvider::Codex {
            super::codex::attach_skill(&mut content, &config.info.commands);
        }
        let mut selection = config.selected.borrow().clone();
        // App Server treats a null effort as "keep the previous turn's override".
        if config.provider == NativeProvider::Codex
            && selection.effort.is_none()
            && let Some(model) = config.current()
        {
            selection.effort = model
                .default_effort
                .clone()
                .filter(|effort| model.efforts.contains(effort));
        }
        Ok(Self {
            content,
            plain_prompt: matches!(blocks, [acp::ContentBlock::Text(block)]
                if !block.text.trim().is_empty() && !block.text.trim_start().starts_with('/')),
            prompt_suggestions: None,
            selection,
            permission_mode: (config.provider == NativeProvider::Codex)
                .then(|| config.permissions.mode()),
        })
    }
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub(super) enum Event {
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

impl Event {
    pub fn apply(self, thread: &mut AcpThread, cx: &mut Context<AcpThread>) -> Result<()> {
        let chunk = |text: String, id: Option<String>| {
            v1::ContentChunk::new(text.into()).message_id(id.map(v1::MessageId::new))
        };
        let update = match self {
            Self::Message { id, user, content } => {
                return if user {
                    thread.upsert_user_message(acp::UserMessage::new(id).content(content.0), cx)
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
                output,
                path,
                additional_paths,
                media,
            } => {
                let kind = match kind.as_str() {
                    "execute" => v1::ToolKind::Execute,
                    "edit" => v1::ToolKind::Edit,
                    "read" => v1::ToolKind::Read,
                    "search" => v1::ToolKind::Search,
                    _ => v1::ToolKind::Other,
                };
                let status = match status.as_str() {
                    "running" => v1::ToolCallStatus::InProgress,
                    "completed" => v1::ToolCallStatus::Completed,
                    _ => v1::ToolCallStatus::Failed,
                };
                let mut tool = v1::ToolCall::new(id, title).kind(kind).status(status);
                let mut content = Vec::new();
                if let Some(output) = output.filter(|text| !text.is_empty()) {
                    content.push(v1::ToolCallContent::Content(v1::Content::new(output)));
                }
                for block in media.0 {
                    content.push(v1::ToolCallContent::Content(v1::Content::new(
                        acp_thread::content::to_v1(block)?,
                    )));
                }
                if !content.is_empty() {
                    tool = tool.content(content);
                }
                if let Some(path) = path {
                    let mut locations = vec![v1::ToolCallLocation::new(path)];
                    // Absolute locations are resolved eagerly. Keep extra patch targets
                    // worktree-relative so replay alone cannot open additional files.
                    for target in additional_paths {
                        let target = std::path::Path::new(&target);
                        let relative = if target.is_absolute() {
                            let Some([root]) = thread.work_dirs().map(|dirs| dirs.paths()) else {
                                continue;
                            };
                            let Ok(relative) = target.strip_prefix(root) else {
                                continue;
                            };
                            relative
                        } else {
                            target
                        };
                        if !relative.as_os_str().is_empty()
                            && relative
                                .components()
                                .all(|part| matches!(part, std::path::Component::Normal(_)))
                        {
                            locations.push(v1::ToolCallLocation::new(relative));
                        }
                    }
                    tool = tool.locations(locations);
                }
                return Ok(thread.upsert_tool_call(tool, cx)?);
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
    pub fn new(provider: NativeProvider, session_id: String) -> Self {
        Self {
            provider,
            session_id,
            instance: uuid::Uuid::new_v4(),
            events: Default::default(),
        }
    }

    pub fn record(&self, turn: Option<&str>, frame: &Value) {
        let mut payload = frame.clone();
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
