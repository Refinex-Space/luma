use super::{
    codex::string,
    domain::Event,
    media::{Blocks, Budget},
};
use crate::session::{
    Change, Content, Execution, FileChange, Input, MessageKind, Mutation, Origin, Plan, Scope,
    Surface, Tokens, Tool, ToolKind, ToolState, Usage, Writer,
};
use anyhow::{Context as _, Result, ensure};
use collections::{HashMap, HashSet};
use serde_json::{Value, json};
use std::path::Path;
use uuid::Uuid;

pub(super) struct Projection {
    pub core: Writer,
    pub patches: HashMap<String, String>,
    pub patch_revisions: HashMap<String, u64>,
    instance: Uuid,
    turn: String,
    media: Budget,
    cursor: Option<u64>,
    // Legacy GPUI keys are flat. Preserve the first native key for existing
    // links and scope subsequent uses to a different turn.
    visible_ids: HashSet<String>,
    aliases: HashMap<String, String>,
}

#[cfg(test)]
impl Default for Projection {
    fn default() -> Self {
        let mut projection = Self::new(Uuid::new_v4(), Path::new("fixture"), "sample", None);
        projection
            .begin("test", Some(1), Origin::Live)
            .expect("test turn");
        projection
    }
}

impl Projection {
    pub fn new(instance: Uuid, cwd: &Path, session: &str, parent: Option<String>) -> Self {
        let scope = Scope {
            agent: "luma.native.codex".into(),
            profile: "openai".into(),
            surface: Surface::Chat,
            project: cwd.to_owned(),
            host_entities: None,
            worktree: cwd.to_owned(),
            session: session.to_owned(),
            instance,
            parent,
        };
        Self {
            core: Writer::new(scope),
            instance,
            turn: String::new(),
            media: Budget::default(),
            cursor: None,
            patches: Default::default(),
            patch_revisions: Default::default(),
            visible_ids: Default::default(),
            aliases: Default::default(),
        }
    }

    pub fn begin(&mut self, id: &str, submission: Option<u64>, origin: Origin) -> Result<()> {
        ensure!(
            self.core.begin(id, submission, origin),
            "Missing or repeated native turn"
        );
        self.turn = id.to_owned();
        self.patches.clear();
        self.patch_revisions.clear();
        self.aliases.clear();
        self.cursor = None;
        Ok(())
    }

    fn key(&mut self, id: &str) -> String {
        if let Some(key) = self.aliases.get(id) {
            return key.clone();
        }
        let mut key = id.to_owned();
        if !self.visible_ids.insert(key.clone()) {
            key = format!("{}:{}:{id}", self.turn.len(), self.turn);
            while !self.visible_ids.insert(key.clone()) {
                key.insert(0, ':');
            }
        }
        self.core.bind_view(key.clone(), id);
        self.aliases.insert(id.to_owned(), key.clone());
        key
    }

    fn apply(&mut self, id: &str, complete: bool, mutation: Mutation) -> Change {
        self.core.apply(
            self.instance,
            &self.turn,
            Input {
                item: id.to_owned(),
                complete,
                cursor: self.cursor,
                mutation,
            },
        )
    }

    pub fn replay(&mut self, turn: &Value, history: &mut Vec<Event>) -> Result<()> {
        let items = turn["items"]
            .as_array()
            .context("Missing Codex turn items")?;
        let state = match turn["status"].as_str() {
            Some("completed") => Execution::Succeeded,
            Some("failed") => Execution::Failed,
            Some("interrupted") => Execution::Cancelled,
            Some("inProgress") => anyhow::bail!("Codex thread is still active"),
            _ => Execution::Unconfirmed,
        };
        // Older transcripts can lack a turn ID. Item IDs provide a stable
        // lifecycle boundary independent of pagination and display positions.
        let id = turn["id"]
            .as_str()
            .map(str::to_owned)
            .or_else(|| {
                items
                    .first()?
                    .get("id")?
                    .as_str()
                    .map(|id| format!("legacy:{id}"))
            })
            .context("Unidentifiable native history turn")?;
        if self
            .core
            .reader()
            .with(|s| s.turns.last().is_some_and(|last| last.id == id))
        {
            return Ok(());
        }
        self.begin(&id, None, Origin::History)?;
        self.core
            .edit_turn(|facts| facts.parent = turn["rootTurnId"].as_str().map(str::to_owned));
        for item in items {
            if let Some(event) = self.item(item, true, true)? {
                ensure!(
                    history.len() < 100_000,
                    "Native history exceeds the replay limit"
                );
                history.push(event);
            }
        }
        self.core.settle(&id, state, Origin::History);
        Ok(())
    }

    fn exists(&self, id: &str, complete: bool) -> bool {
        self.core.reader().with(|s| {
            s.turns
                .last()
                .and_then(|turn| turn.items.get(id))
                .is_some_and(|item| !complete || item.complete)
        })
    }

    pub fn already_finished(&self, params: &Value) -> bool {
        params["itemId"]
            .as_str()
            .or_else(|| params["item"]["id"].as_str())
            .is_some_and(|id| self.exists(id, true))
    }

    fn blocks(&mut self, id: &str, blocks: &[Value], summary: bool) {
        use crate::session::{Block, BlockKind};
        let slots = blocks
            .iter()
            .enumerate()
            .map(|(ordinal, block)| {
                let kind = match block["type"].as_str() {
                    _ if summary => BlockKind::PublicSummary,
                    Some("inputImage" | "image" | "localImage" | "imageGeneration") => {
                        BlockKind::Image
                    }
                    Some("text" | "inputText") => BlockKind::Text,
                    _ => BlockKind::Attachment,
                };
                let key = block["id"]
                    .as_str()
                    .map(str::to_owned)
                    .unwrap_or_else(|| format!("{id}:{kind:?}:{ordinal}"));
                Block { id: key, kind }
            })
            .collect();
        self.core.edit_turn(|turn| {
            turn.blocks.insert(id.to_owned(), slots);
        });
    }

    fn text(&mut self, id: &str, kind: MessageKind, text: String, complete: bool) -> Option<Event> {
        let known = self.exists(id, false);
        let mutation = if complete {
            Mutation::Replace(Content::Text { kind, text })
        } else {
            Mutation::Append(kind, text)
        };
        let change = self.apply(id, complete, mutation);
        let (text, replace) = match change {
            Change::Append(_, text) => (text, false),
            Change::Replace(Content::Text { text, .. }) => (text, known),
            _ => return None,
        };
        let key = self.key(id);
        if kind == MessageKind::Plan {
            return Some(Event::PlanBody {
                id: key,
                text: self.core.reader().with(|state| {
                    state
                        .turns
                        .last()
                        .and_then(|turn| turn.items.get(id))
                        .and_then(|item| match &item.content {
                            Content::Text { text, .. } => Some(text.clone()),
                            _ => None,
                        })
                        .unwrap_or_default()
                }),
            });
        }
        let thought = kind == MessageKind::PublicSummary;
        Some(if replace {
            Event::Snapshot {
                id: key,
                text,
                thought,
            }
        } else if thought {
            Event::Thought {
                id: Some(key),
                text,
            }
        } else if kind == MessageKind::User {
            Event::User {
                id: Some(key),
                text,
            }
        } else {
            Event::Text {
                id: Some(key),
                text,
            }
        })
    }

    pub fn notification(&mut self, method: &str, params: &Value) -> Result<Option<Event>> {
        self.cursor = params["sequence"]
            .as_u64()
            .or_else(|| params["seq"].as_u64());
        Ok(match method {
            "item/reasoning/textDelta" => None,
            "item/reasoning/summaryPartAdded" => {
                let id = string(params, "itemId")?;
                if let Some(index) = params["summaryIndex"].as_u64()
                    && !self.exists(&id, true)
                {
                    self.core.edit_turn(|turn| {
                        let parts = turn.blocks.entry(id.clone()).or_default();
                        let key = format!("{id}:PublicSummary:{index}");
                        if !parts.iter().any(|part| part.id == key) {
                            parts.push(crate::session::Block {
                                id: key,
                                kind: crate::session::BlockKind::PublicSummary,
                            });
                        }
                    });
                }
                None
            }
            "item/agentMessage/delta" | "item/plan/delta" | "item/reasoning/summaryTextDelta" => {
                let kind = match method {
                    "item/plan/delta" => MessageKind::Plan,
                    "item/reasoning/summaryTextDelta" => MessageKind::PublicSummary,
                    _ => MessageKind::Answer,
                };
                let id = string(params, "itemId")?;
                let text = params["delta"]
                    .as_str()
                    .context("Missing text delta")?
                    .to_owned();
                self.text(&id, kind, text, false)
            }
            "item/commandExecution/outputDelta"
            | "item/fileChange/outputDelta"
            | "item/mcpToolCall/progress" => {
                let id = string(params, "itemId")?;
                let delta = params["delta"]
                    .as_str()
                    .or_else(|| params["message"].as_str())
                    .context("Missing tool progress")?;
                if let Change::Output(text) =
                    self.apply(&id, false, Mutation::Output(delta.to_owned()))
                {
                    Some(Event::ToolDelta {
                        id: self.key(&id),
                        text,
                    })
                } else {
                    None
                }
            }
            "item/fileChange/patchUpdated" => self.item(
                &json!({"id":params["itemId"],"type":"fileChange","changes":params["changes"]}),
                false,
                false,
            )?,
            "item/started" | "item/completed" => {
                self.item(&params["item"], method == "item/completed", false)?
            }
            "thread/tokenUsage/updated" if !params["tokenUsage"].is_null() => {
                let data = &params["tokenUsage"];
                let usage = Usage {
                    last: tokens(&data["last"]),
                    overall: tokens(&data["total"]),
                    context_window: data["modelContextWindow"].as_u64(),
                };
                let event = usage.last.total.map(|used| Event::Usage {
                    used,
                    total: usage.context_window,
                    input: usage.last.input,
                    output: usage.last.output,
                });
                self.core.edit_turn(|turn| turn.usage = Some(usage));
                event
            }
            "turn/plan/updated" => {
                let steps = params["plan"]
                    .as_array()
                    .context("Missing plan")?
                    .iter()
                    .map(|step| Ok((string(step, "step")?, string(step, "status")?)))
                    .collect::<Result<Vec<_>>>()?;
                let plan = Plan {
                    explanation: params["explanation"].as_str().map(str::to_owned),
                    steps: steps.clone(),
                };
                if self
                    .core
                    .reader()
                    .with(|s| s.turns.last().and_then(|t| t.plan.as_ref()) == Some(&plan))
                {
                    return Ok(None);
                }
                self.core.edit_turn(|turn| turn.plan = Some(plan));
                Some(Event::TurnPlan { steps })
            }
            "turn/diff/updated" => {
                self.core
                    .edit_turn(|turn| turn.diff = params["diff"].as_str().map(str::to_owned));
                Some(Event::Refresh)
            }
            "turn/started" => {
                self.core.edit_turn(|turn| {
                    turn.parent = params["turn"]["rootTurnId"].as_str().map(str::to_owned)
                });
                None
            }
            "hook/started" | "hook/completed" => {
                if let Some(id) = params["run"]["id"].as_str() {
                    self.core.edit_turn(|turn| {
                        turn.hooks.insert(
                            id.to_owned(),
                            params["run"]["status"]
                                .as_str()
                                .unwrap_or("unknown")
                                .to_owned(),
                        );
                    });
                }
                Some(Event::Refresh)
            }
            "model/rerouted" => {
                let to = string(params, "toModel")?;
                self.core.edit_turn(|turn| {
                    turn.route = Some((
                        params["fromModel"].as_str().unwrap_or_default().to_owned(),
                        to.clone(),
                    ))
                });
                Some(Event::Extension {
                    title: format!("Codex · {to}"),
                })
            }
            "item/autoApprovalReview/started" | "item/autoApprovalReview/completed" => {
                let id = string(params, "reviewId")?;
                let review = crate::session::Review {
                    target: params["targetItemId"].as_str().map(str::to_owned),
                    status: string(&params["review"], "status")?,
                    risk: params["review"]["riskLevel"].as_str().map(str::to_owned),
                };
                self.core.edit_turn(|turn| {
                    if !turn.reviews.get(&id).is_some_and(|old| {
                        old.status != "inProgress" && review.status == "inProgress"
                    }) {
                        turn.reviews.insert(id, review);
                    }
                });
                Some(Event::Refresh)
            }
            "error" => {
                self.core.edit_turn(|turn| {
                    turn.error = Some(
                        if params["willRetry"] == true {
                            "retrying"
                        } else {
                            "error"
                        }
                        .into(),
                    )
                });
                Some(Event::Refresh)
            }
            _ => {
                // Keep a bounded record of unrecognized event classes, not
                // their potentially sensitive or very large payloads.
                if method.len() <= 96
                    && method
                        .bytes()
                        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, b'/' | b'_' | b'-'))
                {
                    self.core.edit_turn(|turn| {
                        if turn.extensions.len() < 32
                            && !turn.extensions.iter().any(|name| name == method)
                        {
                            turn.extensions.push(method.to_owned());
                        }
                    });
                }
                None
            }
        })
    }

    fn item(&mut self, item: &Value, done: bool, replay: bool) -> Result<Option<Event>> {
        let id = string(item, "id")?;
        let kind = string(item, "type")?;
        if self.core.reader().with(|state| {
            state
                .turns
                .last()
                .and_then(|turn| turn.items.get(&id))
                .is_some_and(|item| {
                    (!done && item.complete)
                        || self
                            .cursor
                            .zip(item.cursor)
                            .is_some_and(|(next, last)| next <= last)
                })
        }) {
            return Ok(None);
        }
        let mut media = Blocks::default();
        let mut command_output = None;
        let mut changes = Vec::new();
        let (title, category) = match kind.as_str() {
            "userMessage" => {
                let blocks = item["content"].as_array().context("Missing user content")?;
                self.blocks(&id, blocks, false);
                let mixed = blocks.iter().any(|block| {
                    !matches!(block["type"].as_str(), Some("text" | "skill" | "mention"))
                });
                if mixed {
                    let change = self.apply(
                        &id,
                        done,
                        Mutation::Replace(Content::Attachment {
                            user: true,
                            count: blocks.len(),
                        }),
                    );
                    return Ok((replay && change != Change::None).then(|| Event::Message {
                        id: self.key(&id),
                        user: true,
                        content: self.media.blocks(blocks),
                    }));
                }
                let text = blocks
                    .iter()
                    .filter_map(|block| block["text"].as_str().or_else(|| block["name"].as_str()))
                    .collect::<Vec<_>>()
                    .join("\n");
                let event = self.text(&id, MessageKind::User, text, true);
                return Ok(if replay { event } else { None });
            }
            "agentMessage" | "plan" | "reasoning" => {
                if !done {
                    return Ok(None);
                }
                if kind == "reasoning"
                    && let Some(parts) = item["summary"].as_array()
                {
                    self.blocks(&id, parts, true);
                }
                let (role, text) = match kind.as_str() {
                    "plan" => (
                        MessageKind::Plan,
                        item["text"].as_str().unwrap_or_default().to_owned(),
                    ),
                    "reasoning" => (
                        MessageKind::PublicSummary,
                        item["summary"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .filter_map(Value::as_str)
                            .collect::<Vec<_>>()
                            .join("\n"),
                    ),
                    _ => {
                        if item["phase"] == "final_answer" {
                            self.core.edit_turn(|turn| turn.final_message_seen = true);
                        }
                        (
                            if item["phase"] == "commentary" {
                                MessageKind::Commentary
                            } else {
                                MessageKind::Answer
                            },
                            item["text"].as_str().unwrap_or_default().to_owned(),
                        )
                    }
                };
                if text.is_empty() && !self.exists(&id, false) {
                    return Ok(None);
                }
                return Ok(self.text(&id, role, text, true));
            }
            "commandExecution" => {
                let command = string(item, "command")?;
                command_output = item["aggregatedOutput"].as_str().map(str::to_owned);
                let category = match item["commandActions"].as_array().map(Vec::as_slice) {
                    Some([action])
                        if action["command"] == command
                            && action["type"] == "read"
                            && action["path"].as_str().is_some_and(|path| !path.is_empty()) =>
                    {
                        ToolKind::Read
                    }
                    Some([action])
                        if action["command"] == command
                            && matches!(action["type"].as_str(), Some("search" | "listFiles")) =>
                    {
                        ToolKind::Search
                    }
                    _ => ToolKind::Command,
                };
                (command, category)
            }
            "fileChange" => {
                changes = item["changes"]
                    .as_array()
                    .context("Missing file changes")?
                    .iter()
                    .map(|change| {
                        let path = string(change, "path")?;
                        let destination = change["kind"]["move_path"].as_str().map(str::to_owned);
                        for target in std::iter::once(&path).chain(destination.iter()) {
                            ensure!(
                                !target.trim().is_empty() && !target.chars().any(char::is_control),
                                "Invalid file change path"
                            );
                        }
                        Ok(FileChange {
                            path,
                            destination,
                            operation: change["kind"]["type"]
                                .as_str()
                                .unwrap_or("update")
                                .to_owned(),
                            patch: change["diff"]
                                .as_str()
                                .context("Invalid file change")?
                                .to_owned(),
                        })
                    })
                    .collect::<Result<_>>()?;
                let revised = self.core.reader().with(|state| {
                    state.turns.last().and_then(|turn|turn.items.get(&id)).is_none_or(|item|
                    !matches!(&item.content,Content::Tool(tool) if tool.changes==changes))
                });
                if revised {
                    *self.patch_revisions.entry(id.clone()).or_default() += 1;
                }
                self.patches.remove(&id);
                if !changes.is_empty() {
                    let preview = changes
                        .iter()
                        .map(|file| {
                            let target = match (&*file.operation, &file.destination) {
                                (_, Some(destination)) => format!("{} → {destination}", file.path),
                                ("update", _) => file.path.clone(),
                                (action, _) => format!("{action} · {}", file.path),
                            };
                            format!("{target}\n{}", file.patch)
                        })
                        .collect::<Vec<_>>()
                        .join("\n");
                    if !done {
                        self.patches.insert(id.clone(), preview.clone());
                    }
                    command_output = Some(preview);
                }
                let title = match changes.as_slice() {
                    [file] => file.destination.as_ref().unwrap_or(&file.path).clone(),
                    _ => ui::t("File changes").to_owned(),
                };
                (title, ToolKind::FileChange)
            }
            "imageView" => (ui::t("Inspect image").to_owned(), ToolKind::InspectImage),
            "imageGeneration" if !done => return Ok(None),
            "imageGeneration" if item["status"] == "completed" => {
                self.blocks(&id, std::slice::from_ref(item), false);
                let change = self.apply(
                    &id,
                    true,
                    Mutation::Replace(Content::Attachment {
                        user: false,
                        count: 1,
                    }),
                );
                return Ok((change != Change::None).then(|| Event::Message {
                    id: self.key(&id),
                    user: false,
                    content: self.media.blocks(std::slice::from_ref(item)),
                }));
            }
            "mcpToolCall" => {
                if let Some(blocks) = item["result"]["content"].as_array() {
                    self.blocks(&id, blocks, false);
                    media = self.media.blocks(blocks);
                } else {
                    command_output = item
                        .get("result")
                        .filter(|value| !value.is_null())
                        .map(Value::to_string);
                }
                let server = string(item, "server")?;
                let tool = string(item, "tool")?;
                (format!("{server} · {tool}"), ToolKind::Mcp { server, tool })
            }
            "dynamicToolCall" => {
                if let Some(blocks) = item["contentItems"].as_array() {
                    self.blocks(&id, blocks, false);
                    media = self.media.blocks(blocks);
                }
                let tool = string(item, "tool")?;
                (
                    tool.clone(),
                    ToolKind::Dynamic {
                        namespace: item["namespace"].as_str().map(str::to_owned),
                        tool,
                    },
                )
            }
            "collabAgentToolCall" | "subAgentActivity" => {
                let action = item["tool"]
                    .as_str()
                    .or_else(|| item["kind"].as_str())
                    .unwrap_or("activity")
                    .to_owned();
                let mut children = Vec::new();
                for child in item["receiverThreadIds"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .chain(item["agentThreadId"].as_str())
                    .chain(
                        item["agentsStates"]
                            .as_object()
                            .into_iter()
                            .flat_map(|map| map.keys().map(String::as_str)),
                    )
                {
                    if !children.iter().any(|(id, _)| id == child) {
                        children.push((
                            child.to_owned(),
                            item["agentsStates"][child]["status"]
                                .as_str()
                                .unwrap_or("unknown")
                                .to_owned(),
                        ));
                    }
                }
                command_output = Some(
                    children
                        .iter()
                        .map(|(child, state)| format!("{child} · {state}"))
                        .collect::<Vec<_>>()
                        .join("\n"),
                );
                (
                    format!("{} · {action}", ui::t("Subagents")),
                    ToolKind::Subagent { action, children },
                )
            }
            "webSearch" => (
                item["query"].as_str().unwrap_or("Web search").to_owned(),
                ToolKind::WebSearch,
            ),
            "contextCompaction" => {
                let change = self.apply(&id, done, Mutation::Replace(Content::Compaction));
                return Ok((done && change != Change::None).then(|| Event::Compaction {
                    text: String::new(),
                }));
            }
            "enteredReviewMode" | "exitedReviewMode" => {
                let description = string(item, "review")?;
                let change = self.apply(
                    &id,
                    done,
                    Mutation::Replace(Content::Review {
                        started: kind == "enteredReviewMode",
                        description: description.clone(),
                    }),
                );
                return Ok(
                    (change != Change::None).then_some(Event::Extension { title: description })
                );
            }
            _ => {
                if !done {
                    return Ok(None);
                }
                let title = if kind == "imageGeneration" {
                    ui::t("Image generation failed.").to_owned()
                } else {
                    kind.chars().take(96).collect()
                };
                return Ok((self.apply(
                    &id,
                    true,
                    Mutation::Replace(Content::Extension(title.clone())),
                ) != Change::None)
                    .then_some(Event::Extension { title }));
            }
        };
        let exit_code = item["exitCode"].as_i64();
        let status = match item["status"].as_str() {
            _ if !done => ToolState::Running,
            Some("declined" | "rejected") => ToolState::Declined,
            Some("interrupted" | "cancelled" | "canceled") => ToolState::Cancelled,
            Some("failed") => ToolState::Failed,
            _ if item["success"] == false || exit_code.is_some_and(|code| code != 0) => {
                ToolState::Failed
            }
            _ => ToolState::Succeeded,
        };
        let arguments = item["arguments"]
            .as_object()
            .into_iter()
            .flat_map(|map| map.keys())
            .take(32)
            .map(|key| key.chars().take(64).collect())
            .collect();
        // A read action is evidence for a file count, not a grant to resolve
        // or open arbitrary locations supplied by the runtime.
        let read_path = (category == ToolKind::Read)
            .then(|| {
                item["commandActions"].as_array()?.first()?["path"]
                    .as_str()
                    .map(str::to_owned)
            })
            .flatten();
        let tool = Tool {
            read_path,
            kind: category,
            title,
            arguments,
            working_directory: item["cwd"].as_str().map(str::to_owned),
            read_only: item["readOnlyHint"].as_bool(),
            status,
            changes,
            output: command_output,
            exit_code,
            duration_ms: item["durationMs"].as_u64(),
            media_count: media.0.len(),
        };
        let Change::Replace(Content::Tool(tool)) =
            self.apply(&id, done, Mutation::Replace(Content::Tool(tool)))
        else {
            return Ok(None);
        };
        let kind = match tool.kind {
            ToolKind::Command => "execute",
            ToolKind::Read | ToolKind::InspectImage => "read",
            ToolKind::FileChange => "edit",
            ToolKind::Search | ToolKind::WebSearch => "search",
            _ => "other",
        };
        let status = match tool.status {
            ToolState::Running => "running",
            ToolState::Succeeded => "completed",
            ToolState::Failed => "failed",
            ToolState::Declined => "declined",
            ToolState::Cancelled => "cancelled",
        };
        let mut paths = tool
            .changes
            .into_iter()
            .map(|change| change.destination.unwrap_or(change.path));
        Ok(Some(Event::Tool {
            id: self.key(&id),
            title: tool.title,
            kind: kind.into(),
            status: status.into(),
            output: tool.output,
            path: paths.next(),
            additional_paths: paths.collect(),
            media,
        }))
    }
}

fn tokens(value: &Value) -> Tokens {
    Tokens {
        total: value["totalTokens"].as_u64(),
        input: value["inputTokens"].as_u64(),
        output: value["outputTokens"].as_u64(),
        cached: value["cachedInputTokens"].as_u64(),
        cache_write: value["cacheWriteInputTokens"].as_u64(),
        reasoning: value["reasoningOutputTokens"].as_u64(),
    }
}
