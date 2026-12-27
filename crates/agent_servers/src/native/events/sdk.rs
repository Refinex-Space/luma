use super::*;
use crate::native::{NativeProvider, domain::SessionInfo};
use crate::session::ConnectionState;

impl Projection {
    pub(in crate::native) fn sdk(
        provider: NativeProvider,
        ide_tool: Option<String>,
        instance: Uuid,
        cwd: &Path,
        info: &SessionInfo,
        parent: Option<String>,
    ) -> Self {
        let mut projection = Self::scoped(
            instance,
            cwd,
            &info.session_id,
            parent,
            provider.id().as_ref(),
            if provider == NativeProvider::OpenCode {
                "opencode"
            } else {
                "anthropic-api"
            },
        );
        projection.ide_tool = ide_tool;
        projection.core.update(|snapshot| {
            snapshot.connection = ConnectionState::Ready;
            snapshot.capabilities.clone_from(&info.capabilities);
            snapshot.runtime_version.clone_from(&info.version);
        });
        projection
    }

    pub(in crate::native) fn open_code_delivery(&mut self, status: &str) {
        use crate::session::Delivery;
        if status == "reconciling" {
            self.ide_calls.clear();
        }
        self.core.update(|state| {
            state.connection = if status == "reconciling" {
                ConnectionState::Reconnecting
            } else {
                ConnectionState::Ready
            };
            let Some(submission) = state.turns.last().and_then(|turn| turn.submission) else {
                return;
            };
            if status == "reconciling" {
                state.pending.clear();
            }
            let delivery = match status {
                "submitted" => Delivery::Pending,
                "queued" => Delivery::Accepted,
                "delivered" => Delivery::Delivered,
                "unconfirmed" => Delivery::Unconfirmed,
                _ => return,
            };
            if state.submissions.get(&submission) != Some(&Delivery::Delivered) {
                state.submissions.insert(submission, delivery);
            }
        });
    }

    pub(in crate::native) fn consume_ide_call(
        &mut self,
        call: &str,
        parent: Option<&str>,
        tool: &str,
    ) -> bool {
        // A tool name in model output is not authority. Match the host's
        // authenticated MCP invocation with the live, still-running use.
        self.ide_calls
            .remove(call)
            .is_some_and(|(expected, name)| expected.as_deref() == parent && name == tool)
    }

    pub(in crate::native) fn finish_sdk_text(&mut self, completed: bool) {
        self.core.edit_turn(|turn| {
            if !completed {
                return;
            }
            let Some(id) = turn.order.iter().rev().find(|id| {
                turn.items.get(*id).is_some_and(|item| {
                    matches!(
                        item.content,
                        Content::Text {
                            kind: MessageKind::Answer,
                            ..
                        } | Content::Tool(_)
                    )
                })
            }) else {
                return;
            };
            if let Some(item) = turn.items.get_mut(id)
                && matches!(
                    item.content,
                    Content::Text {
                        kind: MessageKind::Answer,
                        ..
                    }
                )
            {
                item.complete = true;
                turn.final_message_seen = true;
                turn.final_message_id = Some(id.clone());
            }
        });
    }

    pub(in crate::native) fn sdk_event(
        &mut self,
        mut event: Event,
        frame: &Value,
        replay: bool,
    ) -> Option<Event> {
        match &mut event {
            Event::Thought { id: Some(id), text } | Event::Text { id: Some(id), text } => {
                let kind = if frame["type"] == "thought" {
                    MessageKind::PublicSummary
                } else {
                    MessageKind::Answer
                };
                return self.text(id, kind, std::mem::take(text), replay);
            }
            Event::Snapshot { id, text, thought } => {
                let kind = if *thought {
                    MessageKind::PublicSummary
                } else {
                    MessageKind::Answer
                };
                return self.text(id, kind, std::mem::take(text), true);
            }
            Event::Message { id, user, content } => {
                self.apply(
                    id,
                    true,
                    Mutation::Replace(Content::Attachment {
                        user: *user,
                        count: content.0.len(),
                    }),
                );
                *id = self.key(id);
            }
            Event::User { id: Some(id), text } => {
                self.apply(
                    id,
                    true,
                    Mutation::Replace(Content::Text {
                        kind: MessageKind::User,
                        text: text.clone(),
                    }),
                );
                *id = self.key(id);
            }
            Event::Usage {
                used,
                total,
                input,
                output,
            } => {
                self.core.edit_turn(|turn| {
                    turn.usage = Some(Usage {
                        last: Tokens {
                            total: Some(*used),
                            input: *input,
                            output: *output,
                            ..Default::default()
                        },
                        overall: Tokens::default(),
                        context_window: *total,
                    });
                });
            }
            Event::ToolDelta { id, text } => {
                if self.apply(id, false, Mutation::Output(text.clone())) == Change::None {
                    return None;
                }
                *id = self.key(id);
            }
            Event::Tool {
                id,
                title,
                kind,
                status,
                output,
                path,
                additional_paths,
                media,
                ..
            } => {
                let status_value = match status.as_str() {
                    "running" => ToolState::Running,
                    "completed" => ToolState::Succeeded,
                    "declined" => ToolState::Declined,
                    "cancelled" => ToolState::Cancelled,
                    _ => ToolState::Failed,
                };
                let done = status_value != ToolState::Running;
                let parent = frame["parentId"].as_str();
                let code_tool = self
                    .ide_tool
                    .as_deref()
                    .and_then(|name| name.strip_suffix("luma_project_overview_v1"))
                    .and_then(|prefix| title.strip_prefix(prefix))
                    .filter(|name| matches!(*name, crate::code::NAME | crate::resources::NAME));
                if done {
                    self.ide_calls.remove(id);
                } else if !replay
                    && (self.ide_tool.as_deref() == Some(title.as_str()) || code_tool.is_some())
                    && self.ide_calls.len() < 256
                {
                    self.ide_calls.insert(
                        id.clone(),
                        (
                            parent.map(str::to_owned),
                            code_tool.unwrap_or("luma_project_overview_v1").to_owned(),
                        ),
                    );
                }
                let task = kind == "task" || id.starts_with("task:");
                let category = match kind.as_str() {
                    _ if code_tool.is_some() => ToolKind::Mcp {
                        server: "Luma IDE".into(),
                        tool: code_tool.unwrap_or_default().into(),
                    },
                    _ if self.ide_tool.as_deref() == Some(title.as_str()) => ToolKind::Mcp {
                        server: title
                            .strip_suffix("_luma_project_overview_v1")
                            .filter(|name| name.starts_with("luma"))
                            .unwrap_or("luma")
                            .into(),
                        tool: "luma_project_overview_v1".into(),
                    },
                    "execute" => ToolKind::Command,
                    "edit" => ToolKind::FileChange,
                    "read" => ToolKind::Read,
                    "search" => ToolKind::Search,
                    _ if frame["server"].is_string() && frame["tool"].is_string() => {
                        ToolKind::Mcp {
                            server: frame["server"].as_str().unwrap_or_default().into(),
                            tool: frame["tool"].as_str().unwrap_or_default().into(),
                        }
                    }
                    _ if task || matches!(title.as_str(), "Task" | "Agent") => ToolKind::Subagent {
                        action: title.clone(),
                        children: Vec::new(),
                    },
                    _ => title
                        .strip_prefix("mcp__")
                        .and_then(|name| name.split_once("__"))
                        .map(|(server, tool)| ToolKind::Mcp {
                            server: server.into(),
                            tool: tool.into(),
                        })
                        .unwrap_or_else(|| ToolKind::Other(title.clone())),
                };
                if let Some(command) = frame["command"]
                    .as_str()
                    .filter(|_| category == ToolKind::Command)
                {
                    *title = command.to_owned();
                }
                let mut changes: Vec<_> = path
                    .as_ref()
                    .filter(|_| category == ToolKind::FileChange)
                    .map(|path| FileChange {
                        operation: frame["operation"].as_str().unwrap_or("update").into(),
                        path: path.clone(),
                        destination: None,
                        patch: frame["patch"].as_str().unwrap_or_default().to_owned(),
                    })
                    .into_iter()
                    .collect();
                if category == ToolKind::FileChange
                    && let Some(files) = frame["changes"]
                        .as_array()
                        .filter(|files| !files.is_empty())
                {
                    changes = files
                        .iter()
                        .filter_map(|file| {
                            Some(FileChange {
                                path: file["path"].as_str()?.to_owned(),
                                operation: file["operation"]
                                    .as_str()
                                    .unwrap_or("update")
                                    .to_owned(),
                                patch: file["patch"].as_str().unwrap_or_default().to_owned(),
                                destination: file["destination"].as_str().map(str::to_owned),
                            })
                        })
                        .collect();
                    let mut targets = changes
                        .iter()
                        .map(|file| file.destination.as_ref().unwrap_or(&file.path).clone());
                    *path = targets.next();
                    *additional_paths = targets.collect();
                }
                if !changes.is_empty() && self.core.reader().with(|state| {
                    state.turns.last().and_then(|turn| turn.items.get(id)).is_none_or(|item|
                        !matches!(&item.content,Content::Tool(previous) if previous.changes==changes))
                }) {
                    *self.patch_revisions.entry(id.clone()).or_default() += 1;
                }
                let read_path = (category == ToolKind::Read).then(|| path.clone()).flatten();
                let tool = Tool {
                    kind: category,
                    title: title.clone(),
                    arguments: Vec::new(),
                    working_directory: frame["cwd"].as_str().map(str::to_owned),
                    read_only: frame["readOnly"].as_bool(),
                    read_path,
                    read_line: None,
                    result_count: frame["resultCount"].as_u64(),
                    status: status_value,
                    reported_status: Some(status.clone()),
                    changes,
                    patch_revision: self.patch_revisions.get(id).copied(),
                    output: output.clone(),
                    output_truncated: frame["truncated"] == true,
                    exit_code: frame["exitCode"].as_i64(),
                    duration_ms: frame["durationMs"].as_u64(),
                    started_at: (!done && !replay).then(std::time::Instant::now),
                    media_count: media.0.len(),
                    details_hash: 0,
                };
                let Change::Replace(Content::Tool(tool)) =
                    self.apply(id, done, Mutation::Replace(Content::Tool(tool)))
                else {
                    return None;
                };
                *output = tool.output;
                let key = self.key(id);
                if let Some(parent) = parent {
                    self.core.edit_turn(|turn| {
                        turn.parents.insert(id.clone(), parent.to_owned());
                    });
                }
                if task && !replay {
                    let scope = (self.turn.clone(), id.clone());
                    if done && frame["final"] == true {
                        self.background.remove(&scope);
                    } else if self.background.len() < 1024 {
                        self.background.insert(scope, key.clone());
                    }
                }
                *id = key;
            }
            _ => {}
        }
        Some(event)
    }

    // Only an already registered task can change after the human input settles.
    // A completion never starts a turn, accepts an approval or publishes text.
    pub(in crate::native) fn late_task(
        &mut self,
        turn_id: &str,
        mut event: Event,
        final_notification: bool,
    ) -> Option<Event> {
        let Event::Tool {
            id, status, output, ..
        } = &mut event
        else {
            return None;
        };
        let scope = (turn_id.to_owned(), id.clone());
        let key = self.background.get(&scope)?;
        let state = match status.as_str() {
            "completed" => ToolState::Succeeded,
            "failed" => ToolState::Failed,
            "cancelled" => ToolState::Cancelled,
            "running" => ToolState::Running,
            _ => return None,
        };
        self.core.update(|snapshot| {
            let turn = snapshot
                .turns
                .iter_mut()
                .rev()
                .find(|turn| turn.id == turn_id && turn.state.terminal())?;
            let item = turn.items.get_mut(id)?;
            let Content::Tool(tool) = &mut item.content else {
                return None;
            };
            // An update can announce a terminal state before its summary.
            // Only the matching final notification can enrich that state.
            if item.complete && (!final_notification || tool.status != state) {
                return None;
            }
            if !item.complete && tool.status != ToolState::Running {
                return None;
            }
            tool.status = state;
            tool.reported_status = Some(status.clone());
            if output.is_some() {
                tool.output.clone_from(output);
            }
            item.complete = state != ToolState::Running;
            Some(())
        })?;
        id.clone_from(key);
        if final_notification && state != ToolState::Running {
            self.background.remove(&scope);
        }
        Some(event)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn task(status: &str, output: &str) -> Result<Event> {
        Ok(serde_json::from_value(
            json!({"type":"tool","title":"Agent","id":"task:1","kind":"task","status":status,"output":output}),
        )?)
    }

    #[test]
    fn a_late_task_cannot_change_another_turn_or_reopen_authority() -> Result<()> {
        let mut projection = Projection::sdk(
            NativeProvider::Claude,
            None,
            Uuid::new_v4(),
            Path::new("orders"),
            &SessionInfo::default(),
            None,
        );
        projection.begin("one", Some(1), Origin::Live)?;
        let frame = json!({"type":"tool","parentId":"agent"});
        projection
            .sdk_event(task("running", "")?, &frame, false)
            .context("missing task")?;
        assert!(
            projection
                .core
                .settle("one", Execution::Succeeded, Origin::Live)
        );
        assert!(
            projection
                .late_task("one", task("completed", "")?, false)
                .is_some()
        );
        projection.begin("two", Some(2), Origin::Live)?;
        let second = projection
            .sdk_event(task("running", "new")?, &frame, false)
            .context("missing task")?;
        let Event::Tool { id, .. } = second else {
            anyhow::bail!("missing tool")
        };
        assert_ne!(id, "task:1");
        assert!(
            projection
                .late_task("other", task("completed", "wrong")?, true)
                .is_none()
        );
        assert!(
            projection
                .late_task("one", task("failed", "wrong")?, true)
                .is_none()
        );
        assert!(
            projection
                .late_task("one", task("completed", "report")?, true)
                .is_some()
        );
        assert!(
            projection
                .late_task("one", task("completed", "duplicate")?, true)
                .is_none()
        );
        projection.core.reader().with(|snapshot| {
            assert_eq!(
                snapshot.tool("task:1").and_then(|t| t.output.as_deref()),
                Some("report")
            );
            assert_eq!(
                snapshot.tool(&id).and_then(|t| t.output.as_deref()),
                Some("new")
            );
            assert_eq!(
                snapshot
                    .turns
                    .first()
                    .and_then(|t| t.parents.get("task:1"))
                    .map(String::as_str),
                Some("agent")
            );
            assert!(!snapshot.can_advance_queue());
            assert!(snapshot.pending.is_empty());
        });
        Ok(())
    }
}
