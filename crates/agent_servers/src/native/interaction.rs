use super::codex::string;
use acp_thread::{AcpThread, ElicitationEntryId, PermissionRequestId};
use agent_client_protocol::v2::schema as acp;
use anyhow::{Context as _, Result, bail, ensure};
use collections::HashSet;
use gpui::Task;
use serde_json::{Value, json};
use std::collections::BTreeMap;

pub(super) enum Question {
    Permission {
        title: String,
        detail: String,
        turn_scope: bool,
        tool_key: Option<String>,
    },
    Form {
        message: String,
        schema: acp::ElicitationSchema,
        patterns: BTreeMap<String, String>,
    },
}

pub(super) enum Response {
    Ide(super::ide::Permit),
    Decision,
    Patch {
        item: String,
        reason: String,
        preview: String,
        revision: u64,
    },
    McpTool,
    Permissions(Value),
    Sdk,
    UserInput,
    Mcp,
    Form,
}

impl Response {
    pub fn withdraw(&self) {
        if let Self::Ide(permit) = self {
            permit.withdraw();
        }
    }

    pub fn result(self, answer: Value) -> Value {
        let allow = answer == true;
        match self {
            Self::Ide(_) => super::ide::response(Err("IDE access denied")),
            Self::McpTool => {
                json!({"action":if allow {"accept"} else {"decline"},"content":null,"_meta":null})
            }
            Self::Decision | Self::Patch { .. } => {
                json!({"decision": if allow {"accept"} else {"decline"}})
            }
            Self::Permissions(permissions) => {
                json!({"permissions": if allow {permissions} else {json!({})},"scope":"turn"})
            }
            Self::Sdk => json!({"allow": allow}),
            Self::Form => match answer["action"].as_str() {
                Some("accept") if answer["content"].is_object() => {
                    json!({"action":"accept","content":answer["content"]})
                }
                Some("decline") => json!({"action":"decline"}),
                _ => json!({"action":"cancel"}),
            },
            Self::Mcp => {
                let result = Self::Form.result(answer);
                json!({"action":result["action"],"content":result["content"],"_meta":null})
            }
            Self::UserInput => {
                let mut answers = serde_json::Map::new();
                if answer["action"] == "accept"
                    && let Some(content) = answer["content"].as_object()
                {
                    for (key, value) in content {
                        if let Some(text) = value.as_str() {
                            answers.insert(key.clone(), json!({"answers":[text]}));
                        }
                    }
                }
                json!({"answers":answers})
            }
        }
    }
}

pub(super) fn question(method: &str, params: &Value) -> Result<(Question, Response)> {
    let reason = params["reason"].as_str().unwrap_or_default();
    let (title, detail, response) = match method {
        "approve" => (
            string(params, "title")?,
            params["detail"].as_str().unwrap_or_default().to_owned(),
            Response::Sdk,
        ),
        "item/commandExecution/requestApproval" => {
            ensure!(
                params["kind"]
                    .as_str()
                    .is_none_or(|kind| matches!(kind, "command" | "humanCommand")),
                "Unsupported command request"
            );
            ensure!(
                params["additionalPermissions"].is_null(),
                "Unsupported additional permissions"
            );
            if !params["availableDecisions"].is_null() {
                let choices = params["availableDecisions"]
                    .as_array()
                    .context("Invalid approval decisions")?;
                ensure!(
                    choices.iter().any(|decision| decision == "accept")
                        && choices.iter().any(|decision| decision == "decline"),
                    "No single-action approval offered"
                );
            }
            // App Server deliberately omits command and cwd for managed network requests.
            if !params["networkApprovalContext"].is_null() {
                let network = &params["networkApprovalContext"];
                let protocol = string(network, "protocol")?;
                let host = string(network, "host")?;
                ensure!(
                    matches!(
                        protocol.as_str(),
                        "http" | "https" | "socks5Tcp" | "socks5Udp"
                    ) && host.len() <= 512
                        && host.bytes().all(|byte| byte.is_ascii_alphanumeric()
                            || matches!(byte, b'.' | b'-' | b'_' | b':' | b'[' | b']'))
                        && host.bytes().any(|byte| byte.is_ascii_alphanumeric())
                        && params["command"].is_null()
                        && params["cwd"].is_null(),
                    "Invalid network approval"
                );
                (
                    ui::t("Network access").to_owned(),
                    format!("{protocol} · {host}\n{reason}"),
                    Response::Decision,
                )
            } else {
                let command = string(params, "command")?;
                let cwd = string(params, "cwd")?;
                ensure!(
                    !command.trim().is_empty() && !cwd.trim().is_empty(),
                    "Missing command target"
                );
                (
                    ui::t("Terminal").to_owned(),
                    format!("{cwd}\n{command}\n{reason}"),
                    Response::Decision,
                )
            }
        }
        "item/fileChange/requestApproval" => {
            ensure!(
                params["grantRoot"].is_null(),
                "Session-wide file grants are unsupported"
            );
            let root = string(params, "patchPreview")?;
            ensure!(!root.trim().is_empty(), "Missing file change target");
            (
                ui::t("File changes").to_owned(),
                format!("{root}\n{reason}"),
                Response::Patch {
                    item: string(params, "itemId")?,
                    reason: reason.to_owned(),
                    preview: root,
                    revision: params["patchRevision"].as_u64().unwrap_or_default(),
                },
            )
        }
        "item/permissions/requestApproval" => {
            let mut permissions = params["permissions"].clone();
            let map = permissions
                .as_object_mut()
                .context("Invalid permission profile")?;
            map.retain(|_, item| !item.is_null());
            ensure!(
                map.keys()
                    .all(|key| matches!(key.as_str(), "network" | "fileSystem")),
                "Unsupported permission profile"
            );
            (
                ui::t("Allow for this turn, including subsequent actions").to_owned(),
                format!("{reason}\n{}", serde_json::to_string_pretty(&permissions)?),
                Response::Permissions(permissions),
            )
        }
        "item/tool/requestUserInput" => {
            let mut properties = serde_json::Map::new();
            let mut required = Vec::new();
            for entry in params["questions"]
                .as_array()
                .context("Invalid questions")?
            {
                ensure!(entry["isSecret"] != true, "Secret input is not supported");
                let key = string(entry, "id")?;
                let mut field = json!({"type":"string","title":string(entry,"question")?});
                if let Some(header) = entry["header"].as_str().filter(|text| !text.is_empty()) {
                    field["description"] = json!(header);
                }
                if !entry["options"].is_null() {
                    let options = entry["options"].as_array().context("Invalid options")?;
                    if !options.is_empty() {
                        let choices = options.iter().map(|option| {
                            let label = string(option,"label")?;
                            Ok(json!({"const":label,"title":label,"description":option["description"]}))
                        }).collect::<Result<Vec<_>>>()?;
                        field["oneOf"] = Value::Array(choices);
                        field["x-luma-custom"] = json!(entry["isOther"] == true);
                    }
                }
                required.push(key.clone());
                ensure!(
                    properties.insert(key, field).is_none(),
                    "Duplicate native question"
                );
            }
            let schema = json!({"type":"object","properties":properties,"required":required});
            return Ok((form("Codex".to_owned(), schema)?, Response::UserInput));
        }
        "mcpServer/elicitation/request" if params["mode"] == "form" => {
            let metadata = &params["_meta"];
            // Only Codex's privileged discriminator makes an empty form a tool approval.
            // Never echo the advertised session or persistent grant options in a reply.
            if !metadata["codex_approval_kind"].is_null() {
                ensure!(
                    metadata["codex_approval_kind"] == "mcp_tool_call"
                        && params["requestedSchema"]["type"] == "object"
                        && params["requestedSchema"]["properties"]
                            .as_object()
                            .is_some_and(|fields| fields.is_empty())
                        && params["requestedSchema"]
                            .get("required")
                            .is_none_or(|required| required.as_array().is_some_and(Vec::is_empty)),
                    "Unsupported privileged request"
                );
                let title = format!(
                    "MCP · {} · {}",
                    string(params, "serverName")?,
                    string(metadata, "tool_name")?
                );
                let mut detail = string(params, "message")?;
                if let Some(arguments) = metadata
                    .get("tool_params_display")
                    .filter(|value| !value.is_null())
                    .or_else(|| metadata.get("tool_params").filter(|value| !value.is_null()))
                {
                    let mut arguments = acp_thread::tool_display_value(arguments);
                    super::domain::redact(&mut arguments);
                    detail.push('\n');
                    detail.push_str(&serde_json::to_string_pretty(&arguments)?);
                }
                return Ok((
                    Question::Permission {
                        title,
                        detail,
                        turn_scope: false,
                        tool_key: None,
                    },
                    Response::McpTool,
                ));
            }
            let message = format!(
                "{} · {}",
                string(params, "serverName")?,
                string(params, "message")?
            );
            return Ok((
                form(message, params["requestedSchema"].clone())?,
                Response::Mcp,
            ));
        }
        "form" => {
            let id = string(params, "id")?;
            ensure!(
                id.len() <= 512 && !id.contains(char::is_control),
                "Invalid form identifier"
            );
            return Ok((
                form(string(params, "message")?, params["schema"].clone())?,
                Response::Form,
            ));
        }
        _ => bail!("Unsupported native request"),
    };
    Ok((
        Question::Permission {
            title,
            detail,
            turn_scope: matches!(response, Response::Permissions(_)),
            tool_key: None,
        },
        response,
    ))
}

fn valid_key(key: &str) -> bool {
    !key.trim().is_empty()
        && key.len() <= 256
        && !key.contains(char::is_control)
        && !matches!(key, "__proto__" | "constructor" | "prototype")
}

// The ACP types accept unknown fields and default several malformed properties.
// Reject ambiguous input before deserializing so a bad enum cannot become free text.
fn normalize_choices(value: &mut Value, multiple: bool) -> Result<()> {
    let spec = value.as_object_mut().context("Invalid choice schema")?;
    let key = if multiple { "anyOf" } else { "oneOf" };
    if let Some(names) = spec.remove("enumNames") {
        let names = names.as_array().context("Invalid choice labels")?;
        let values = spec.remove("enum").context("Missing choice values")?;
        let values = values.as_array().context("Invalid choice values")?;
        ensure!(
            !spec.contains_key(key) && names.len() == values.len(),
            "Invalid choice labels"
        );
        spec.insert(
            key.to_owned(),
            Value::Array(
                values
                    .iter()
                    .zip(names)
                    .map(|(value, title)| json!({"const":value,"title":title}))
                    .collect(),
            ),
        );
    }
    ensure!(
        !(spec.contains_key("enum") && spec.contains_key(key)),
        "Ambiguous choice constraints"
    );
    let titled = spec.contains_key(key);
    if multiple {
        ensure!(
            spec.get("type").is_none_or(|kind| kind == "string"),
            "Only string choices are supported"
        );
        if titled {
            spec.remove("type");
        } else {
            spec.insert("type".to_owned(), "string".into());
        }
    }
    let Some(options) = spec.get(if titled { key } else { "enum" }) else {
        ensure!(!multiple, "Missing array options");
        return Ok(());
    };
    let values = options.as_array().context("Invalid choices")?;
    ensure!(
        (1..=256).contains(&values.len()),
        "Invalid number of choices"
    );
    let mut seen = HashSet::default();
    for option in values {
        let choice = if titled {
            ensure!(
                !private_description(option)
                    && option["title"]
                        .as_str()
                        .is_some_and(|title| !title.trim().is_empty()),
                "Missing or sensitive choice title"
            );
            &option["const"]
        } else {
            option
        };
        let choice = choice.as_str().context("Non-string choice")?;
        ensure!(
            !sensitive_prompt(choice) && seen.insert(choice),
            "Invalid option value"
        );
    }
    Ok(())
}

fn sensitive_prompt(text: &str) -> bool {
    let folded = text.to_ascii_lowercase();
    let normalized = folded.replace([' ', '-', '_'], "");
    [
        "password",
        "passphrase",
        "apikey",
        "privatekey",
        "accesstoken",
        "refreshtoken",
        "clientsecret",
        "onetimecode",
        "密码",
        "口令",
        "密钥",
        "私钥",
        "验证码",
        "令牌",
    ]
    .iter()
    .any(|term| normalized.contains(term))
        || folded
            .split(|ch: char| !ch.is_alphanumeric())
            .any(|word| matches!(word, "secret" | "otp" | "pin"))
}

fn private_description(schema: &Value) -> bool {
    ["title", "description", "placeholder"]
        .iter()
        .any(|key| schema[*key].as_str().is_some_and(sensitive_prompt))
}

fn has_unresolved_conditions(value: &Value) -> bool {
    [
        "when",
        "if",
        "then",
        "else",
        "dependentRequired",
        "dependentSchemas",
    ]
    .iter()
    .any(|key| value.get(*key).is_some())
}

fn form(message: String, mut wire: Value) -> Result<Question> {
    ensure!(
        !message.trim().is_empty()
            && message.len() <= 16 * 1024
            && !sensitive_prompt(&message)
            && !private_description(&wire)
            && !has_unresolved_conditions(&wire)
            && wire["type"] == "object"
            && serde_json::to_vec(&wire)?.len() <= 256 * 1024,
        "Invalid form"
    );
    let required = match wire.get("required") {
        None | Some(Value::Null) => Vec::new(),
        Some(list) => serde_json::from_value::<Vec<String>>(list.clone())?,
    };
    let properties = wire
        .get_mut("properties")
        .and_then(Value::as_object_mut)
        .context("Missing form fields")?;
    ensure!(
        (1..=64).contains(&properties.len())
            && required.iter().all(|key| properties.contains_key(key)),
        "Incomplete form"
    );
    let mut patterns = BTreeMap::new();
    for (name, field) in properties {
        ensure!(
            valid_key(name)
                && !sensitive_prompt(name)
                && !private_description(field)
                && field.is_object()
                && !has_unresolved_conditions(field)
                && field["writeOnly"] != true
                && field["hidden"] != true
                && field["isSecret"] != true
                && field["secret"] != true
                && !matches!(
                    field["format"].as_str(),
                    Some("password" | "secret" | "token")
                )
                && !name.eq_ignore_ascii_case("token"),
            "Unsupported private field"
        );
        let custom = field["x-luma-custom"] == true;
        match field["type"].as_str() {
            Some("string") => {
                normalize_choices(field, false)?;
                if let Some(pattern) = field.get("pattern") {
                    let pattern = pattern.as_str().context("Invalid field pattern")?;
                    ensure!(pattern.len() <= 16384, "Pattern is too large");
                    patterns.insert(name.clone(), pattern.to_owned());
                }
                ensure!(
                    !custom || field["oneOf"].is_array() || field["enum"].is_array(),
                    "Custom choice without options"
                );
            }
            Some("array") => {
                normalize_choices(&mut field["items"], true)?;
                if required.contains(name) && field["minItems"].as_u64().unwrap_or_default() == 0 {
                    field["minItems"] = 1.into();
                }
            }
            Some("number" | "integer" | "boolean") if !custom => {}
            _ => bail!("Unsupported form field"),
        }
        for (lower, upper) in [
            ("minimum", "maximum"),
            ("minLength", "maxLength"),
            ("minItems", "maxItems"),
        ] {
            for key in [lower, upper] {
                ensure!(
                    field.get(key).is_none_or(Value::is_number),
                    "Invalid form constraint"
                );
            }
            if let (Some(min), Some(max)) = (field[lower].as_f64(), field[upper].as_f64()) {
                ensure!(min <= max, "Contradictory constraints");
            }
        }
        field["_meta"] = json!({"luma.custom":custom});
    }
    wire["_meta"] = json!({"luma.native":true});
    let schema: acp::ElicitationSchema = serde_json::from_value(wire)?;
    ensure!(
        schema
            .properties
            .values()
            .all(acp_thread::is_renderable_elicitation_property),
        "Unsupported native question"
    );
    Ok(Question::Form {
        message,
        schema,
        patterns,
    })
}

pub(super) enum Pending {
    Permission(PermissionRequestId),
    Form(ElicitationEntryId),
}

impl Pending {
    pub fn withdraw(self, thread: &mut AcpThread, cx: &mut gpui::Context<AcpThread>) {
        match self {
            Self::Permission(id) => thread.cancel_permission_request(id, cx),
            Self::Form(id) => thread.cancel_elicitation(&id, cx),
        }
    }
}

impl Question {
    pub(super) fn for_tool(mut self, key: Option<&str>) -> Self {
        if let Self::Permission { tool_key, .. } = &mut self {
            *tool_key = key.map(str::to_owned);
        }
        self
    }

    pub fn present(
        self,
        thread: &mut AcpThread,
        cx: &mut gpui::Context<AcpThread>,
    ) -> Result<(Pending, Task<Value>)> {
        let session = thread.session_id().clone();
        match self {
            Self::Permission {
                title,
                detail,
                turn_scope,
                tool_key,
            } => {
                let mut meta = acp::Meta::from_iter([("luma.turnScope".into(), turn_scope.into())]);
                // A tool subject in ACP is an update, so adding a synthetic
                // one here could replace the runtime's real tool snapshot.
                if let Some(key) = tool_key.filter(|key| {
                    thread
                        .tool_call(&acp::ToolCallId::new(key.as_str()))
                        .is_some()
                }) {
                    meta.insert("luma.toolCallId".into(), key.into());
                } else if let Some(index) = thread.entries().len().checked_sub(1) {
                    meta.insert("luma.afterEntry".into(), index.into());
                }
                let request = acp::RequestPermissionRequest::new(
                    session,
                    title,
                    vec![
                        acp::PermissionOption::new(
                            "allow",
                            if turn_scope {
                                ui::t("Allow for this turn, including subsequent actions")
                            } else {
                                ui::t("Allow once")
                            },
                            acp::PermissionOptionKind::AllowOnce,
                        ),
                        acp::PermissionOption::new(
                            "deny",
                            ui::t("Deny"),
                            acp::PermissionOptionKind::RejectOnce,
                        ),
                    ],
                )
                .description(detail)
                .meta(meta);
                let (id, answer) = thread.request_permission(request, cx)?;
                let task = cx.spawn(async move |_, _| {
                    Value::Bool(matches!(answer.await,acp::RequestPermissionOutcome::Selected(choice) if choice.option_id.0.as_ref()=="allow"))
                });
                Ok((Pending::Permission(id), task))
            }
            Self::Form {
                message,
                schema,
                patterns,
            } => {
                let mode = acp::ElicitationFormMode::new(
                    acp::ElicitationSessionScope::new(session),
                    schema,
                );
                let (id, answer) = thread.request_elicitation_with_id(
                    acp_thread::elicitation::ElicitationRequest {
                        request: acp::CreateElicitationRequest::new(
                            acp::ElicitationMode::Form(mode),
                            message,
                        ),
                        v1_string_patterns: patterns,
                    },
                    cx,
                )?;
                Ok((
                    Pending::Form(id),
                    cx.spawn(async move |_, _| {
                        serde_json::to_value(answer.await).unwrap_or(Value::Null)
                    }),
                ))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use acp_thread::AgentConnection as _;

    #[gpui::test]
    async fn approval_keeps_the_existing_tool_and_scope_until_withdrawn(
        cx: &mut gpui::TestAppContext,
    ) {
        let fs = crate::e2e_tests::init_test(cx).await;
        let root = util::path!("/project");
        fs.insert_tree(root, json!({})).await;
        let project = project::Project::test(fs, [root.as_ref()], cx).await;
        let connection = std::rc::Rc::new(acp_thread::StubAgentConnection::new());
        let thread = cx
            .update(|cx| {
                connection.new_session(project, util::path_list::PathList::new(&[root]), cx)
            })
            .await
            .expect("isolated session");
        for key in [Some("actual-call"), Some("unknown"), None] {
            let (request, _) = question(
                "item/permissions/requestApproval",
                &json!({"permissions":{"network":{"enabled":true}}}),
            )
            .expect("turn grant");
            let answer = thread.update(cx, |thread, cx| {
                thread
                    .upsert_wire_tool_call(
                        acp::ToolCallUpdate::new("actual-call").title("Check files"),
                        cx,
                    )
                    .expect("tool");
                let (pending, answer) = request.for_tool(key).present(thread, cx).expect("pending");
                let Pending::Permission(id) = pending else {
                    panic!("expected permission")
                };
                let request = thread
                    .permission_request(id)
                    .and_then(|record| record.generic_request())
                    .expect("same request");
                assert!(request.subject.is_none());
                let meta = request.meta.as_ref().expect("native scope");
                assert_eq!(meta.get("luma.turnScope"), Some(&json!(true)));
                if key == Some("actual-call") {
                    assert_eq!(meta.get("luma.toolCallId"), Some(&json!("actual-call")));
                    assert!(!meta.contains_key("luma.afterEntry"));
                } else {
                    assert_eq!(meta.get("luma.afterEntry"), Some(&json!(0)));
                    assert!(!meta.contains_key("luma.toolCallId"));
                }
                assert_eq!(thread.entries().len(), 1);
                pending.withdraw(thread, cx);
                thread.select_permission_option(id, "allow".into(), cx);
                answer
            });
            assert_eq!(answer.await, Value::Bool(false));
        }
    }

    #[test]
    fn conditional_fields_and_sensitive_choices_cannot_become_plain_text_inputs() {
        // OpenCode resolves dependencies before sending a visible page. A
        // still-conditional page must never silently submit hidden answers.
        for field in [
            json!({"type":"string","when":[{"key":"enabled","op":"eq","value":true}]}),
            json!({"type":"string","x-luma-custom":true,
                "oneOf":[{"const":"work","title":"Enter your password"}]}),
            json!({"type":"array","items":{"anyOf":[
                {"const":"other","title":"Other","description":"Enter your API key"}
            ]}}),
        ] {
            assert!(
                form(
                    "Choose".into(),
                    json!({
                        "type":"object","properties":{"choice":field}
                    })
                )
                .is_err()
            );
        }
    }

    #[test]
    fn permissions_require_an_explicit_scope_and_target() -> Result<()> {
        assert!(question("item/fileChange/requestApproval", &json!({})).is_err());
        assert!(
            question(
                "item/commandExecution/requestApproval",
                &json!({"kind":"unknown","command":"pwd","cwd":"/"})
            )
            .is_err()
        );
        let (request, response) = question(
            "item/permissions/requestApproval",
            &json!({"permissions":{"network":{"enabled":true}}}),
        )?;
        let Question::Permission { title, .. } = request else {
            bail!("Missing approval");
        };
        assert!(title.contains(ui::t("Allow for this turn, including subsequent actions")));
        assert_eq!(response.result(Value::Bool(true))["scope"], "turn");
        let (_, response) = question(
            "item/permissions/requestApproval",
            &json!({"permissions":{"network":{"enabled":true}}}),
        )?;
        assert_eq!(
            response.result(Value::Bool(false))["permissions"],
            json!({})
        );
        Ok(())
    }

    #[test]
    fn interactive_questions_are_not_permission_grants() -> Result<()> {
        let params = json!({"questions":[{"id":"lang","question":"Language?","isOther":false,"options":[{"label":"Rust"}]}]});
        let (request, response) = question("item/tool/requestUserInput", &params)?;
        assert!(matches!(request, Question::Form { .. }));
        assert_eq!(
            response.result(json!({"action":"accept","content":{"lang":"Rust"}}))["answers"]["lang"]
                ["answers"],
            json!(["Rust"])
        );
        assert!(
            question(
                "item/tool/requestUserInput",
                &json!({"questions":[{"id":"x","question":"Secret","isSecret":true}]})
            )
            .is_err()
        );
        Ok(())
    }
    #[test]
    fn network_requests_name_the_target_without_requiring_a_shell_command() -> Result<()> {
        let (prompt, response) = question(
            "item/commandExecution/requestApproval",
            &json!({
                "kind":"command","networkApprovalContext":{"protocol":"https","host":"example.test"}
            }),
        )?;
        let Question::Permission {
            detail, turn_scope, ..
        } = prompt
        else {
            bail!("Missing approval")
        };
        assert!(detail.contains("example.test") && detail.contains("https") && !turn_scope);
        assert_eq!(response.result(json!(true)), json!({"decision":"accept"}));
        for host in ["", "x\ny", "username@host", "https://example.test"] {
            assert!(
                question(
                    "item/commandExecution/requestApproval",
                    &json!({"networkApprovalContext":{"protocol":"https","host":host}})
                )
                .is_err()
            );
        }
        Ok(())
    }

    #[test]
    fn codex_other_does_not_erase_choices_and_malformed_forms_fail_locally() -> Result<()> {
        let params = json!({"questions":[{"id":"lang","question":"Language?","isOther":true,"options":[{"label":"Rust","description":"native"}]}]});
        let (prompt, response) = question("item/tool/requestUserInput", &params)?;
        let Question::Form { schema, .. } = prompt else {
            bail!("Missing form")
        };
        let value = serde_json::to_value(schema)?;
        assert_eq!(value["properties"]["lang"]["oneOf"][0]["const"], "Rust");
        assert_eq!(
            value["properties"]["lang"]["oneOf"][0]["description"],
            "native"
        );
        assert_eq!(value["properties"]["lang"]["_meta"]["luma.custom"], true);
        assert_eq!(
            response.result(json!({"action":"accept","content":{"lang":"Go"}})),
            json!({"answers":{"lang":{"answers":["Go"]}}})
        );
        assert!(question("mcpServer/elicitation/request",&json!({"mode":"form","message":"choose","serverName":"native","requestedSchema":{"type":"object","properties":{},"required":["missing"]}})).is_err());
        Ok(())
    }
    #[test]
    fn codex_mcp_approval_redacts_nested_and_serialized_display_arguments() -> Result<()> {
        let arguments = json!({
            "id": "visible-target",
            "accounts": [{"clientSecret": "fixture-secret", "privateKey": "fixture-key"}],
            "nested": {"CLIENT.SECRET": "fixture-client", "private_key": "fixture-private"},
            "image": {"type": "image", "path": "fixture-image"},
        });
        for (source, value) in [
            ("tool_params", arguments.clone()),
            ("tool_params_display", arguments.clone()),
            ("tool_params_display", Value::String(arguments.to_string())),
        ] {
            let mut params = json!({
                "mode":"form", "serverName":"inventory", "message":"Read the item?",
                "_meta":{"codex_approval_kind":"mcp_tool_call", "tool_name":"read",
                    "tool_params":{"id":"fixture-fallback"}},
                "requestedSchema":{"type":"object","properties":{}}
            });
            params["_meta"][source] = value.clone();
            let (prompt, _) = question("mcpServer/elicitation/request", &params)?;
            let Question::Permission { detail, .. } = prompt else {
                bail!("Expected an approval");
            };
            assert!(detail.contains("visible-target"));
            assert!(!detail.contains("fixture-"));
            assert!(detail.contains("[REDACTED]"));
            assert_eq!(params["_meta"][source], value);
        }
        Ok(())
    }

    #[test]
    fn codex_mcp_approval_is_explicit_and_never_persists() -> Result<()> {
        let mut args = json!({"mode":"form","serverName":"inventory","message":"Read the item?",
            "_meta":{"codex_approval_kind":"mcp_tool_call","tool_name":"read","tool_params":{"id":"123"},"persist":["session","always"]},
            "requestedSchema":{"type":"object","properties":{}}});
        for allow in [true, false] {
            let (ask, respond) = question("mcpServer/elicitation/request", &args)?;
            let Question::Permission {
                title,
                detail,
                turn_scope,
                ..
            } = ask
            else {
                bail!("Must be an approval");
            };
            assert!(
                !turn_scope
                    && title.contains("inventory")
                    && title.contains("read")
                    && detail.contains("123")
            );
            let answer = respond.result(json!(allow));
            assert_eq!(answer["action"], if allow { "accept" } else { "decline" });
            assert!(answer["_meta"].is_null());
        }
        args["_meta"]["codex_approval_kind"] = json!("unknown");
        assert!(question("mcpServer/elicitation/request", &args).is_err());
        Ok(())
    }

    #[test]
    fn sdk_form_constraints_survive_and_declines_carry_no_values() -> Result<()> {
        let schema = json!({"type":"object","properties":{
            "branch":{"type":"string","pattern":"^release/","minLength":9},
            "features":{"type":"array","items":{"anyOf":[{"const":"lint","title":"Lint"}]},"x-luma-custom":true},
            "mode":{"type":"string","enum":["a","b"],"enumNames":["Alpha","Beta"]},
            "count":{"type":"integer","minimum":1,"maximum":9},
            "enabled":{"type":"boolean","default":true}
        },"required":["branch","features"]});
        let (request, reply) = question(
            "form",
            &json!({"id":"request","message":"Test","schema":schema}),
        )?;
        let Question::Form {
            schema, patterns, ..
        } = request
        else {
            bail!("Missing form");
        };
        let wire = serde_json::to_value(schema)?;
        assert_eq!(wire["_meta"]["luma.native"], true);
        assert_eq!(wire["properties"]["features"]["minItems"], 1);
        assert_eq!(wire["properties"]["mode"]["oneOf"][0]["title"], "Alpha");
        assert_eq!(
            patterns.get("branch").map(String::as_str),
            Some("^release/")
        );
        assert_eq!(
            reply.result(json!({"action":"decline","content":{"branch":"not sent"}})),
            json!({"action":"decline"})
        );
        for invalid in [
            json!({"type":"string","hidden":true}),
            json!({"type":"string","format":"password"}),
            json!({"type":"boolean","writeOnly":true}),
            json!({"type":"string","oneOf":[]}),
            json!({"type":"integer","minimum":3,"maximum":1}),
            json!({"type":"url"}),
        ] {
            assert!(
                form(
                    "Test".to_owned(),
                    json!({"type":"object","properties":{"one":invalid}})
                )
                .is_err()
            );
        }
        Ok(())
    }
}
