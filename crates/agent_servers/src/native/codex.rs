use super::{
    domain::{Event, Model, NativeCommand, SessionInfo},
    wire::Wire,
};
use anyhow::{Context as _, Result, bail, ensure};
use collections::{HashMap, HashSet};
use serde_json::{Value, json};
use std::path::Path;

pub(super) fn string(value: &Value, key: &str) -> Result<String> {
    value[key]
        .as_str()
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
        .with_context(|| format!("Missing native field {key}"))
}

pub(super) async fn initialize(wire: &mut Wire, version: &str) -> Result<String> {
    let result = wire
        .call(
            "initialize",
            json!({
                "clientInfo": {"name":"luma","title":"Luma","version":version},
                "capabilities":{"experimentalApi":false,"requestAttestation":false}
            }),
        )
        .await?;
    wire.write(json!({"method":"initialized"})).await?;
    let agent = string(&result, "userAgent")?;
    Ok(agent
        .split_whitespace()
        .next()
        .and_then(|value| value.split_once('/'))
        .map_or("unknown", |(_, version)| version)
        .to_owned())
}

pub(super) fn login_details(result: &Value) -> Result<(String, String)> {
    ensure!(
        result["type"] == "chatgpt",
        "Unexpected Codex authentication method"
    );
    let text = string(result, "authUrl")?;
    let url =
        http_client::Url::parse(&text).map_err(|_| anyhow::anyhow!("Invalid Codex login URL"))?;
    ensure!(
        url.scheme() == "https"
            && url.host_str() == Some("auth.openai.com")
            && url.port().is_none()
            && url.username().is_empty()
            && url.password().is_none(),
        "Unexpected Codex login origin"
    );
    Ok((string(result, "loginId")?, text))
}

#[derive(PartialEq)]
pub(super) struct Account {
    identity: String,
    plan: Option<String>,
}

pub(super) async fn account(wire: &mut Wire) -> Result<Account> {
    let result = wire
        .call("account/read", json!({"refreshToken":false}))
        .await?;
    let account = &result["account"];
    if account["type"] != "chatgpt" {
        return Err(acp_thread::AuthRequired::new()
            .with_description(
                ui::t("Use Codex with ChatGPT. API keys and Luma model credentials are separate.")
                    .to_owned(),
            )
            .into());
    }
    Ok(Account {
        identity: result["userId"]
            .as_str()
            .filter(|id| !id.is_empty())
            .or_else(|| account["email"].as_str().filter(|email| !email.is_empty()))
            .context("Codex did not identify the signed-in ChatGPT account")?
            .to_owned(),
        plan: account["planType"].as_str().map(str::to_owned),
    })
}

async fn pages(wire: &mut Wire, method: &'static str, mut params: Value) -> Result<Vec<Value>> {
    let mut data = Vec::new();
    let mut seen = HashSet::default();
    loop {
        let mut page = wire.call(method, params.clone()).await?;
        let Value::Array(items) = page["data"].take() else {
            bail!("Invalid native {method} response")
        };
        ensure!(
            data.len() + items.len() <= 100_000,
            "Native history exceeds the replay limit"
        );
        data.extend(items);
        let Some(cursor) = page["nextCursor"].as_str() else {
            break;
        };
        ensure!(
            seen.insert(cursor.to_owned()) && seen.len() < 1024,
            "Invalid native pagination"
        );
        params["cursor"] = cursor.into();
    }
    Ok(data)
}

pub(super) fn model(item: Value) -> Option<Model> {
    if item["hidden"] == true {
        return None;
    }
    let id = item["model"]
        .as_str()
        .or_else(|| item["id"].as_str())?
        .to_owned();
    Some(Model {
        name: item["displayName"].as_str().unwrap_or(&id).to_owned(),
        default_effort: item["defaultReasoningEffort"].as_str().map(str::to_owned),
        efforts: item["supportedReasoningEfforts"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|option| option["reasoningEffort"].as_str().map(str::to_owned))
            .collect(),
        fast: item["additionalSpeedTiers"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|value| value == "fast")
            || item["serviceTiers"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|value| value["id"] == "fast" || value["id"] == "priority"),
        image: Some(
            item["inputModalities"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|value| value == "image"),
        ),
        id,
    })
}

fn verify_thread(thread: &Value, id: Option<&str>, cwd: &Path) -> Result<String> {
    let actual = string(thread, "id")?;
    ensure!(
        id.is_none_or(|id| id == actual)
            && thread["modelProvider"] == "openai"
            && Path::new(&string(thread, "cwd")?) == cwd,
        "Codex returned a different project, thread or model provider"
    );
    Ok(actual)
}

pub(super) async fn open(
    wire: &mut Wire,
    cwd: &Path,
    original: Option<String>,
    fork: bool,
    version: &str,
) -> Result<(Account, SessionInfo)> {
    let version = initialize(wire, version).await?;
    let account = account(wire).await?;
    let models = pages(
        wire,
        "model/list",
        json!({"modelProvider":"openai","limit":100}),
    )
    .await?
    .into_iter()
    .filter_map(model)
    .collect::<Vec<_>>();
    let mut commands = vec![NativeCommand {
        name: "compact".into(),
        description: ui::t("Context compaction").to_owned(),
        codex_skill_path: None,
    }];
    let skills = wire.call("skills/list", json!({"cwds":[cwd]})).await;
    let supports_skills = match skills {
        Ok(catalog) => {
            for entry in catalog["data"].as_array().into_iter().flatten() {
                if entry["cwd"].as_str().map(Path::new) != Some(cwd) {
                    continue;
                }
                for skill in entry["skills"].as_array().into_iter().flatten() {
                    if skill["enabled"] == true && skill["name"] != "compact" {
                        commands.push(NativeCommand {
                            name: string(skill, "name")?,
                            description: skill["description"]
                                .as_str()
                                .unwrap_or_default()
                                .to_owned(),
                            codex_skill_path: Some(string(skill, "path")?),
                        });
                    }
                }
            }
            true
        }
        Err(error) if error.is::<super::wire::Rejection>() => false,
        Err(error) => return Err(error),
    };
    let mut params = json!({
        "cwd":cwd,"modelProvider":"openai","sandbox":"read-only",
        "approvalPolicy":"on-request","approvalsReviewer":"user"
    });
    let method = if let Some(original) = &original {
        let previous = wire
            .call(
                "thread/read",
                json!({"threadId":original,"includeTurns":false}),
            )
            .await?;
        verify_thread(&previous["thread"], Some(original), cwd)?;
        params["threadId"] = original.clone().into();
        if fork { "thread/fork" } else { "thread/resume" }
    } else {
        "thread/start"
    };
    let response = wire.call(method, params).await?;
    let thread = &response["thread"];
    let session_id = verify_thread(thread, original.as_deref().filter(|_| !fork), cwd)?;
    ensure!(
        response["modelProvider"] == "openai"
            && Path::new(&string(&response, "cwd")?) == cwd
            && response["approvalPolicy"] == "on-request"
            && response["sandbox"]["type"] == "readOnly"
            && response["sandbox"]["networkAccess"] != true
            && response["approvalsReviewer"]
                .as_str()
                .is_none_or(|reviewer| reviewer == "user"),
        "Unexpected Codex permission or provider settings"
    );
    let mut history = Vec::new();
    if original.is_some() {
        let turns = if !response["turnsBackwardsCursor"].is_null()
            || !response["itemsBackwardsCursor"].is_null()
            || thread["turns"].as_array().is_some_and(|turns| {
                turns.iter().any(|turn| {
                    turn["itemsView"]
                        .as_str()
                        .is_some_and(|view| view != "full")
                })
            }) {
            pages(
                wire,
                "thread/turns/list",
                json!({"threadId":session_id,"sortDirection":"asc","itemsView":"full","limit":32}),
            )
            .await?
        } else {
            thread["turns"]
                .as_array()
                .context("Missing Codex thread history")?
                .clone()
        };
        for turn in turns {
            ensure!(
                turn["status"] != "inProgress",
                "Codex thread is still active"
            );
            let mut projection = Projection::default();
            for item in turn["items"]
                .as_array()
                .context("Missing Codex turn items")?
            {
                if let Some(event) = projection.item(item, true, true)? {
                    history.push(event);
                }
            }
        }
    }
    let mut capabilities = [
        "approval",
        "questions",
        "sandbox",
        "steer",
        "interrupt",
        "resume",
        "fork",
        "subagents",
        "mcp",
        "terminal",
        "files",
        "compaction",
        "usage",
        "extensions",
    ]
    .map(str::to_owned)
    .to_vec();
    if supports_skills {
        capabilities.push("skills".into());
    }
    if !models.is_empty() {
        capabilities.push("model".into());
    }
    let model = string(&response, "model")?;
    let effort = response["reasoningEffort"]
        .as_str()
        .filter(|effort| {
            models
                .iter()
                .any(|entry| entry.id == model && entry.efforts.iter().any(|value| value == effort))
        })
        .map(str::to_owned);
    let fast = matches!(response["serviceTier"].as_str(), Some("fast" | "priority"))
        && models.iter().any(|entry| entry.id == model && entry.fast);
    let info = SessionInfo {
        fast,
        commands,
        session_id,
        version,
        capabilities,
        models,
        model: Some(model),
        effort,
        plan: account.plan.clone(),
        history,
    };
    Ok((account, info))
}

pub(super) fn attach_skill(content: &mut Vec<Value>, commands: &[NativeCommand]) {
    let Some(first) = content.first_mut() else {
        return;
    };
    let Some(text) = first["text"]
        .as_str()
        .and_then(|text| text.strip_prefix('/'))
    else {
        return;
    };
    let Some(name) = text.split_whitespace().next() else {
        return;
    };
    let Some(skill) = commands.iter().find(|command| command.name == name) else {
        return;
    };
    if let Some(path) = &skill.codex_skill_path {
        first["text"] = format!("${text}").into();
        content.push(json!({"type":"skill","name":skill.name,"path":path}));
    }
}

pub(super) fn turn_params(thread: &str, input: Value, steer: Option<&str>) -> Result<Value> {
    let content = input["content"]
        .as_array()
        .context("Missing native input")?
        .iter()
        .map(|block| {
            if block["type"] == "skill" {
                return Ok(block.clone());
            }
            if block["type"] == "image" {
                let url = format!(
                    "data:{};base64,{}",
                    string(block, "mimeType")?,
                    string(block, "data")?
                );
                Ok(json!({"type":"image","url":url}))
            } else {
                Ok(json!({"type":"text","text":block["text"],"text_elements":[]}))
            }
        })
        .collect::<Result<Vec<_>>>()?;
    if let Some(turn) = steer {
        return Ok(json!({"threadId":thread,"expectedTurnId":turn,"input":content}));
    }
    let policy = if input["workspaceWrite"] == true {
        json!({"type":"workspaceWrite","writableRoots":[],"networkAccess":false,"excludeTmpdirEnvVar":true,"excludeSlashTmp":true})
    } else {
        json!({"type":"readOnly","networkAccess":false})
    };
    Ok(
        json!({"threadId":thread,"input":content,"model":input["model"],"effort":input["effort"],
        "serviceTier": if input["fast"] == true { Some("fast") } else { None },
        "approvalPolicy":"on-request","sandboxPolicy":policy}),
    )
}

#[derive(Default)]
pub(super) struct Projection {
    text: HashMap<String, String>,
    output: HashMap<String, String>,
    finished: HashSet<String>,
    pub patches: HashMap<String, String>,
}

impl Projection {
    pub fn notification(&mut self, method: &str, params: &Value) -> Result<Option<Event>> {
        Ok(match method {
            "item/agentMessage/delta"
            | "item/reasoning/summaryTextDelta"
            | "item/reasoning/textDelta"
            | "item/plan/delta" => {
                let id = string(params, "itemId")?;
                if self.finished.contains(&id) {
                    return Ok(None);
                }
                let text = params["delta"]
                    .as_str()
                    .context("Missing Codex text delta")?
                    .to_owned();
                self.text.entry(id.clone()).or_default().push_str(&text);
                Some(if method == "item/agentMessage/delta" {
                    Event::Text { text, id: Some(id) }
                } else {
                    Event::Thought { text, id: Some(id) }
                })
            }
            "item/commandExecution/outputDelta" | "item/fileChange/outputDelta" => {
                let id = string(params, "itemId")?;
                let delta = params["delta"].as_str().context("Missing output delta")?;
                if self.finished.contains(&id) {
                    return Ok(None);
                }
                let output = self.output.entry(id.clone()).or_default();
                if output.len() < 1024 * 1024 {
                    output.push_str(delta);
                }
                Some(Event::ToolDelta {
                    id,
                    text: delta.to_owned(),
                })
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
                let usage = &params["tokenUsage"];
                let last = &usage["last"];
                Some(Event::Usage {
                    used: last["totalTokens"]
                        .as_u64()
                        .context("Missing token usage")?,
                    total: usage["modelContextWindow"].as_u64(),
                    input: last["inputTokens"].as_u64(),
                    output: last["outputTokens"].as_u64(),
                })
            }
            "turn/plan/updated" => {
                let steps = params["plan"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|step| {
                        Some(format!(
                            "- {} · {}",
                            step["step"].as_str()?,
                            step["status"].as_str()?
                        ))
                    })
                    .collect::<Vec<_>>();
                Some(Event::Extension {
                    title: steps.join("\n"),
                })
            }
            "model/rerouted" => Some(Event::Extension {
                title: format!("Codex · {}", string(params, "toModel")?),
            }),
            _ => None,
        })
    }

    fn item(&mut self, item: &Value, done: bool, replay: bool) -> Result<Option<Event>> {
        let id = string(item, "id")?;
        let kind = string(item, "type")?;
        if self.finished.contains(&id) {
            return Ok(None);
        }
        if done {
            self.finished.insert(id.clone());
        }
        let mut output = self.output.remove(&id);
        let mut path = None;
        let (title, tool_kind) = match kind.as_str() {
            "userMessage" if replay => {
                let text = item["content"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|block| match block["type"].as_str()? {
                        "text" => block["text"].as_str(),
                        "skill" | "mention" => block["name"].as_str(),
                        _ => Some("[Attachment]"),
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                return Ok(Some(Event::User { text, id: Some(id) }));
            }
            "userMessage" => return Ok(None),
            "agentMessage" | "plan" | "reasoning" => {
                if !done {
                    return Ok(None);
                }
                let text = if kind == "reasoning" {
                    item["summary"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>()
                        .join("\n")
                } else {
                    item["text"].as_str().unwrap_or_default().to_owned()
                };
                let text = match self.text.remove(&id) {
                    Some(prefix)
                        if !text.starts_with(&prefix)
                            && (!text.is_empty() || kind == "agentMessage") =>
                    {
                        return Ok(Some(Event::Snapshot {
                            id,
                            text,
                            thought: kind != "agentMessage",
                        }));
                    }
                    Some(prefix) => text.strip_prefix(&prefix).unwrap_or_default().to_owned(),
                    None => text,
                };
                if text.is_empty() {
                    return Ok(None);
                }
                return Ok(Some(if kind == "agentMessage" {
                    Event::Text { text, id: Some(id) }
                } else {
                    Event::Thought { text, id: Some(id) }
                }));
            }
            "contextCompaction" => {
                return Ok(done.then(|| Event::Compaction {
                    text: String::new(),
                }));
            }
            "commandExecution" => {
                output = item["aggregatedOutput"]
                    .as_str()
                    .map(str::to_owned)
                    .or(output);
                (string(item, "command")?, "execute")
            }
            "fileChange" => {
                let changes = item["changes"].as_array().context("Missing file changes")?;
                self.patches.remove(&id);
                if !changes.is_empty() {
                    let details = changes
                        .iter()
                        .map(|change| {
                            let target = string(change, "path")?;
                            let diff = change["diff"].as_str().context("Invalid file change")?;
                            ensure!(
                                !target.trim().is_empty() && !target.contains(char::is_control),
                                "Invalid file change path"
                            );
                            Ok(format!("{target}\n{diff}"))
                        })
                        .collect::<Result<Vec<_>>>()?
                        .join("\n");
                    path = changes
                        .first()
                        .and_then(|change| change["path"].as_str())
                        .map(str::to_owned);
                    if !done {
                        self.patches.insert(id.clone(), details.clone());
                    }
                    output = Some(details);
                }
                (
                    path.clone()
                        .unwrap_or_else(|| ui::t("File changes").to_owned()),
                    "edit",
                )
            }
            "mcpToolCall" => {
                output = item
                    .get("result")
                    .filter(|result| !result.is_null())
                    .map(Value::to_string);
                (
                    format!("{} · {}", string(item, "server")?, string(item, "tool")?),
                    "other",
                )
            }
            "collabAgentToolCall" => {
                output = item.get("agentsStates").map(Value::to_string);
                (
                    format!("{} · {}", ui::t("Subagents"), string(item, "tool")?),
                    "other",
                )
            }
            "subAgentActivity" => (
                format!(
                    "{} · {}",
                    ui::t("Subagents"),
                    item["agentPath"].as_str().unwrap_or_default()
                ),
                "other",
            ),
            "dynamicToolCall" => (string(item, "tool")?, "other"),
            "webSearch" => (
                item["query"].as_str().unwrap_or("Web search").to_owned(),
                "search",
            ),
            _ => return Ok(done.then_some(Event::Extension { title: kind })),
        };
        let status = if !done {
            "running"
        } else if matches!(
            item["status"].as_str(),
            Some("failed" | "declined" | "interrupted" | "cancelled" | "canceled")
        ) || item["success"] == false
            || item["exitCode"].as_i64().is_some_and(|code| code != 0)
        {
            "failed"
        } else {
            "completed"
        };
        Ok(Some(Event::Tool {
            id,
            title,
            kind: tool_kind.to_owned(),
            status: status.to_owned(),
            output,
            path,
        }))
    }
}

impl Account {
    pub fn identity_matches(&self, previous: &Self) -> bool {
        self.identity == previous.identity
    }
}
