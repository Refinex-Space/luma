use super::super::subagent_card::ChildProgress;
use super::*;
use agent_servers::session::{FileChange, Tool, ToolKind, ToolState};
use agent_servers::{NativeProvider, SessionTools};

struct TimelineTool<'a> {
    index: usize,
    call: &'a ToolCall,
    facts: Option<&'a Tool>,
    provider: Option<NativeProvider>,
    expanded: bool,
}

enum Preview {
    Patch,
    FailedCommand,
    Output,
}

impl TimelineTool<'_> {
    fn command(&self) -> bool {
        self.call.kind() == &acp_v2::ToolKind::Execute
            || self
                .facts
                .is_some_and(|tool| matches!(tool.kind, ToolKind::Read | ToolKind::Search))
    }

    fn title(&self, cx: &App) -> (IconName, String) {
        let label: &str = self.call.label.read(cx).source();
        let mut title = match self.facts.map(|tool| &tool.kind) {
            Some(ToolKind::Mcp { server, tool }) => {
                (IconName::ToolHammer, format!("MCP · {server} · {tool}"))
            }
            Some(ToolKind::Dynamic { namespace, tool }) => {
                let origin = match namespace.as_deref() {
                    Some("skill" | "skills") => ui::t("Skill"),
                    Some(name) => name,
                    None => ui::t("Tool call"),
                };
                (IconName::ToolHammer, format!("{origin} · {tool}"))
            }
            Some(ToolKind::Subagent { action, children }) => {
                let label = match children.as_slice() {
                    [(child, _)] => format!("{} · {child}", ui::t("Subagent")),
                    _ => format!("{} · {action}", ui::t("Subagents")),
                };
                (IconName::AgentActivity, label)
            }
            Some(ToolKind::WebSearch) => {
                (IconName::ToolWeb, format!("{} · {label}", ui::t("Search")))
            }
            Some(ToolKind::FileChange) => (IconName::FileDiff, ui::t("File changes").to_owned()),
            _ => match self.call.kind() {
                acp_v2::ToolKind::Read if !self.call.locations.is_empty() => {
                    (IconName::File, ui::t("Read").to_owned())
                }
                acp_v2::ToolKind::Read => (
                    IconName::File,
                    tool_summary::tool_summary(self.call, cx).unwrap_or_else(|| label.to_owned()),
                ),
                acp_v2::ToolKind::Search => (
                    IconName::ToolSearch,
                    tool_summary::tool_summary(self.call, cx)
                        .unwrap_or_else(|| format!("{} · {label}", ui::t("Search"))),
                ),
                acp_v2::ToolKind::Execute => {
                    (IconName::ToolTerminal, util::redact::redact_command(label))
                }
                acp_v2::ToolKind::Fetch => (
                    IconName::ToolWeb,
                    tool_summary::tool_summary(self.call, cx)
                        .unwrap_or_else(|| ui::t("Fetch page").to_owned()),
                ),
                acp_v2::ToolKind::Edit => (IconName::FileDiff, ui::t("File changes").to_owned()),
                _ => {
                    let mut name = self.call.tool_name.as_deref().unwrap_or(label);
                    if name.trim_start().starts_with(['{', '[']) || name.len() > 256 {
                        name = ui::t("Tool call");
                    }
                    (IconName::ToolHammer, name.to_owned())
                }
            },
        };
        if let Some(count) = self.facts.and_then(|tool| tool.result_count) {
            title.1 = format!("{} · {count}", title.1);
        }
        title
    }

    fn indicators(&self, started_at: Option<Instant>, cx: &App) -> Div {
        let status = self.call.status();
        let mut row = h_flex().flex_none().gap_1();
        let Some(tool) = self.facts else {
            return row.children(tool_status_label(status, cx));
        };
        let indicator = |text: String, color| {
            Label::new(text)
                .size(LabelSize::XSmall)
                .color(crate::ui::tool_status_color(color, cx))
        };
        if let ToolKind::Subagent { children, .. } = &tool.kind {
            let progress = ChildProgress::from_children(children);
            if !children.is_empty() {
                row = row.child(indicator(
                    format!("{}/{}", progress.completed, children.len()),
                    Color::Muted,
                ));
            }
            if progress.failed {
                row = row.child(indicator(ui::t("Failed").into(), Color::Error));
            }
            if progress.waiting {
                row = row.child(indicator(
                    ui::t("Awaiting Confirmation").into(),
                    Color::Warning,
                ));
            }
            if progress.running && !progress.failed && !progress.waiting {
                row = row.child(indicator(ui::t("Running").into(), Color::Accent));
            }
            if progress.failed || progress.waiting || progress.running {
                return row;
            }
        }
        if tool.kind == ToolKind::FileChange {
            let state = match (tool.status, tool.reported_status.as_deref()) {
                (_, Some("conflict" | "conflicted")) => Some((ui::t("Conflict"), Color::Error)),
                (_, Some("reverted" | "undone")) => Some((ui::t("Reverted"), Color::Muted)),
                (ToolState::Running, _) => Some((ui::t("Proposed"), Color::Accent)),
                (ToolState::Succeeded, Some("completed" | "applied")) => {
                    Some((ui::t("Applied"), Color::Muted))
                }
                _ => None,
            };
            if let Some((text, color)) = state {
                return row.child(indicator(text.into(), color));
            }
        }
        let duration = tool.duration_ms.map(Duration::from_millis).or_else(|| {
            started_at
                .filter(|_| status == ToolCallStatus::InProgress && tool.started_at.is_some())
                .map(|start| {
                    cx.background_executor()
                        .now()
                        .saturating_duration_since(start)
                })
        });
        if let Some(duration) =
            duration.filter(|value| tool.duration_ms.is_some() || value.as_secs() > 0)
        {
            let elapsed = if duration.as_secs() == 0 && tool.duration_ms.is_some() {
                format!("{} ms", duration.as_millis())
            } else {
                duration_alt_display(duration)
            };
            row = row.child(indicator(elapsed, Color::Muted));
        }
        if let Some(code) = tool
            .exit_code
            .filter(|code| tool.kind == ToolKind::Command || *code != 0)
        {
            row = row.child(indicator(
                format!("{} {code}", ui::t("Exit code")),
                if code == 0 {
                    Color::Muted
                } else {
                    Color::Error
                },
            ));
            if code != 0 && status == ToolCallStatus::Failed {
                return row;
            }
        }
        row.children(tool_status_label(status, cx))
    }
}

fn native_read_path(tool: &Tool) -> Option<PathBuf> {
    let path = Path::new(tool.read_path.as_deref()?);
    Some(
        tool.working_directory
            .as_deref()
            .map_or_else(|| path.to_owned(), |cwd| Path::new(cwd).join(path)),
    )
}

fn file_target(file: &FileChange) -> &str {
    file.destination.as_deref().unwrap_or(&file.path)
}

fn file_action(file: &FileChange) -> &'static str {
    match file.operation.as_str() {
        _ if file.destination.is_some() => ui::t("Move"),
        "add" | "create" => ui::t("Create"),
        "delete" | "remove" => ui::t("Delete"),
        _ => ui::t("Edit"),
    }
}

fn output_scroll(id: impl Into<ElementId>, text: String, cx: &App) -> Stateful<Div> {
    div()
        .id(id)
        .flex()
        .w_full()
        .min_w_0()
        .overflow_x_scroll()
        .restrict_scroll_to_axis()
        .whitespace_nowrap()
        .child(
            div()
                .flex_none()
                .child(Label::new(text).buffer_font(cx).size(LabelSize::Small)),
        )
}

impl ThreadView {
    pub(super) fn open_native_tool_location(
        &self,
        location: &ToolCallLocation,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if NativeProvider::from_id(&self.thread.read(cx).connection().agent_id()).is_none() {
            return false;
        }
        if let Some((_, path)) = self.timeline_target(&location.path, cx)
            && let Some(path) = path.to_str()
        {
            let row = location.line.unwrap_or(1).saturating_sub(1);
            self.open_diff_location(path, Point::new(row, 0), false, window, cx);
        }
        true
    }

    pub(super) fn timeline_target(&self, file: &Path, cx: &App) -> Option<(ProjectPath, PathBuf)> {
        let [root] = self.thread.read(cx).work_dirs()?.paths() else {
            return None;
        };
        let path = agent_servers::session::relative_tool_path(file, Some(root))?;
        Some((self.edit_target_path(path, cx)?, root.join(path)))
    }

    pub(super) fn render_timeline_tool(
        &self,
        active_session_id: &acp_v2::SessionId,
        entry_ix: usize,
        call: &ToolCall,
        focus_handle: &FocusHandle,
        layout: ToolCallLayout,
        window: &Window,
        cx: &Context<Self>,
    ) -> Option<Div> {
        let provider = NativeProvider::from_id(&self.thread.read(cx).connection().agent_id());
        if call.sandbox_not_applied.is_some()
            || call.content().iter().any(|content| {
                matches!(
                    content,
                    ToolCallContent::Diff(_)
                        | ToolCallContent::LegacyDiff { .. }
                        | ToolCallContent::DiffPatch { .. }
                )
            })
            || !(matches!(
                call.kind(),
                acp_v2::ToolKind::Read
                    | acp_v2::ToolKind::Search
                    | acp_v2::ToolKind::Fetch
                    | acp_v2::ToolKind::Other
                    | acp_v2::ToolKind::Execute
            ) || (provider.is_some() && *call.kind() == acp_v2::ToolKind::Edit))
        {
            return None;
        }
        let expanded = self
            .entry_view_state
            .read(cx)
            .is_tool_call_content_visible(call);
        let render = |facts: Option<&Tool>| {
            let row = TimelineTool {
                index: entry_ix,
                call,
                facts,
                provider,
                expanded,
            };
            let mut body = v_flex()
                .min_w_0()
                .my_0p5()
                .when(layout == ToolCallLayout::Standalone, |body| body.mx_4())
                .when(expanded, |body| {
                    body.rounded_md()
                        .border_1()
                        .border_color(self.tool_card_border_color(cx))
                })
                .child(self.timeline_header(&row, cx));
            if let Some(tool) = facts.filter(|tool| !tool.changes.is_empty()) {
                body = body.child(self.timeline_files(&row, tool, cx));
            }
            if expanded {
                let mut details = v_flex()
                    .id(("tool-details", entry_ix))
                    .debug_selector(move || format!("tool-details-{entry_ix}"))
                    .w_full()
                    .min_w_0()
                    .max_h(rems(20.))
                    .overflow_y_scroll()
                    .px_2()
                    .py_1()
                    .gap_1()
                    .border_t_1()
                    .border_color(self.tool_card_border_color(cx))
                    .when_some(
                        self.entry_view_state.read(cx).tool_detail_scroll(entry_ix),
                        |details, handle| details.track_scroll(&handle),
                    );
                let agent = provider
                    .map(|provider| provider.label().to_owned())
                    .unwrap_or_else(|| self.thread.read(cx).connection().agent_id().to_string());
                let source = match facts.map(|tool| &tool.kind) {
                    Some(ToolKind::Mcp { server, tool }) => {
                        format!("{agent} · MCP · {server} · {tool}")
                    }
                    Some(ToolKind::Dynamic { namespace, tool }) => format!(
                        "{agent} · {} · {tool}",
                        namespace.as_deref().unwrap_or_else(|| ui::t("Tool call"))
                    ),
                    _ => agent,
                };
                details = details.child(
                    Label::new(source)
                        .size(LabelSize::XSmall)
                        .color(crate::ui::tool_status_color(Color::Muted, cx))
                        .truncate(),
                );
                if let Some(directory) = facts.and_then(|tool| tool.working_directory.as_deref()) {
                    details = details.child(output_scroll(
                        "tool-cwd",
                        format!("{} · {directory}", ui::t("Working directory")),
                        cx,
                    ));
                }
                if row.command() {
                    let command = facts
                        .map(|tool| tool.title.as_str())
                        .unwrap_or_else(|| call.label.read(cx).source());
                    let command = util::redact::redact_command(command);
                    details = details.child(
                        h_flex()
                            .w_full()
                            .min_w_0()
                            .gap_1()
                            .child(div().flex_1().min_w_0().child(
                                // Wrap the command independently of its output. Keep very
                                // large scripts in a local scroller so they cannot hide logs.
                                if command.len() <= 512 {
                                    div().id("tool-command").w_full().min_w_0().child(
                                        Label::new(command.clone())
                                            .buffer_font(cx)
                                            .size(LabelSize::Small),
                                    )
                                } else {
                                    output_scroll("tool-command", command.clone(), cx)
                                },
                            ))
                            .child(
                                CopyButton::new("tool-copy-command", command)
                                    .tooltip_label(ui::t("Copy Command")),
                            ),
                    );
                }
                details =
                    details.children(self.render_tool_input(entry_ix, call, true, window, cx));
                let patch = facts.filter(|tool| !tool.changes.is_empty());
                if let Some(tool) = patch {
                    details = details.child(self.timeline_patch(&row, tool, cx));
                } else if call.locations.len() > 1 {
                    details = details.children(call.locations.iter().enumerate().map(
                        |(file_ix, location)| {
                            self.timeline_file_button(
                                &row,
                                file_ix,
                                location.path.clone(),
                                location.line,
                                None,
                                cx,
                            )
                        },
                    ));
                }
                if let Some(tool) = facts
                    && let ToolKind::Subagent { children, .. } = &tool.kind
                {
                    details = details.children(children.iter().filter(|_| children.len() > 1).map(
                        |(id, status)| {
                            let progress =
                                ChildProgress::from_children(&[(id.clone(), status.clone())]);
                            let color = if progress.failed {
                                Color::Error
                            } else if progress.waiting {
                                Color::Warning
                            } else {
                                Color::Muted
                            };
                            h_flex()
                                .id(format!("child-{id}"))
                                .min_w_0()
                                .gap_2()
                                .child(
                                    div().flex_1().min_w_0().child(
                                        Label::new(id.clone())
                                            .size(LabelSize::Small)
                                            .truncate_middle(),
                                    ),
                                )
                                .child(
                                    Label::new(
                                        if progress.failed {
                                            ui::t("Failed")
                                        } else if progress.completed > 0 {
                                            ui::t("Completed")
                                        } else if progress.running {
                                            ui::t("Running")
                                        } else if progress.waiting {
                                            ui::t("Awaiting Confirmation")
                                        } else {
                                            status.as_str()
                                        }
                                        .to_owned(),
                                    )
                                    .size(LabelSize::Small)
                                    .color(crate::ui::tool_status_color(color, cx)),
                                )
                        },
                    ));
                }
                let structured = facts.and_then(|tool| {
                    let output = tool.output.as_deref()?;
                    match &tool.kind {
                        ToolKind::Mcp { .. } | ToolKind::Dynamic { .. }
                            if output.trim_start().starts_with(['{', '[']) =>
                        {
                            Some(output)
                        }
                        ToolKind::Subagent { children, .. } if children.len() == 1 => {
                            let (name, status) = children.first()?;
                            let prefix = format!("{name} · {status}\n");
                            output.strip_prefix(&prefix)
                        }
                        _ => None,
                    }
                });
                let command_text = row
                    .command()
                    .then(|| {
                        facts
                            .and_then(|tool| tool.output.as_deref())
                            .or_else(|| call.content().first()?.text_content(cx))
                    })
                    .flatten();
                let text = call.content().iter().any(|content| {
                    content
                        .text_content(cx)
                        .is_some_and(|text| !text.is_empty())
                });
                if text && patch.is_none() {
                    details = details.child(self.timeline_output_actions(&row, cx));
                }
                if let Some(output) = command_text.or(structured)
                    && !self.thread_search_visible
                {
                    let (preview, truncated) = tool_summary::output_preview(output);
                    details = details
                        .when(truncated, |details| {
                            details.child(
                                Label::new(ui::t("Showing the end of the output"))
                                    .size(LabelSize::XSmall)
                                    .color(crate::ui::tool_status_color(Color::Muted, cx)),
                            )
                        })
                        .when(facts.is_some_and(|tool| tool.output_truncated), |details| {
                            details.child(
                                Label::new(ui::t("Output was truncated"))
                                    .size(LabelSize::XSmall)
                                    .color(Color::Warning),
                            )
                        })
                        .child(
                            output_scroll("command-output", preview, cx)
                                .debug_selector(move || format!("tool-call-output-{entry_ix}-0")),
                        );
                }
                for (content_ix, content) in call.content().iter().enumerate() {
                    if !self.thread_search_visible
                        && (patch.is_some()
                            || (command_text.or(structured).is_some()
                                && content_ix == 0
                                && content.text_content(cx).is_some()))
                    {
                        continue;
                    }
                    let output_id = format!("tool-call-output-{entry_ix}-{content_ix}");
                    let output = self.render_tool_call_content(
                        active_session_id,
                        entry_ix,
                        content,
                        content_ix,
                        call,
                        true,
                        matches!(
                            call.status(),
                            ToolCallStatus::Failed
                                | ToolCallStatus::Canceled
                                | ToolCallStatus::Rejected
                        ),
                        focus_handle,
                        window,
                        cx,
                    );
                    details = details.child(
                        div()
                            .min_w_0()
                            .id(output_id.clone())
                            .debug_selector(move || output_id.clone())
                            .child(output),
                    );
                }
                body = body.child(details);
            }
            body
        };
        Some(
            if let Some(session) = SessionTools::for_thread(&self.thread, cx) {
                session
                    .facts
                    .with(|snapshot| render(snapshot.tool(&call.id.0)))
            } else {
                render(None)
            },
        )
    }

    fn timeline_header(&self, row: &TimelineTool<'_>, cx: &Context<Self>) -> Div {
        let index = row.index;
        let call = row.call;
        let id = call.id.clone();
        let (icon, title) = row.title(cx);
        let location = match row.facts {
            Some(tool) if !tool.changes.is_empty() => None,
            Some(tool) if tool.read_path.is_some() => {
                native_read_path(tool).map(|path| (path, tool.read_line))
            }
            _ => match call.locations.as_slice() {
                [location] => Some((location.path.clone(), location.line)),
                _ => None,
            },
        };
        let toggle = if row.expanded {
            ui::t("Hide details")
        } else {
            ui::t("Expand")
        };
        let file_read = location.is_some() && *call.kind() == acp_v2::ToolKind::Read;
        let active_read = file_read && call.status() == ToolCallStatus::InProgress;
        let label = if active_read {
            format!("{toggle} · {title} · {}", ui::t("Running"))
        } else {
            format!("{toggle} · {title}")
        };
        let command = *call.kind() == acp_v2::ToolKind::Execute;
        let button = ButtonLike::new(("tool-toggle", index))
            .full_width()
            .tab_index(0isize)
            .aria_expanded(row.expanded)
            .aria_label(label.clone())
            .tooltip(Tooltip::text(label))
            .child(
                h_flex()
                    .w_full()
                    .min_w_0()
                    .gap_1p5()
                    .child(Icon::new(icon).size(IconSize::Small).color(if active_read {
                        Color::Accent
                    } else {
                        Color::Muted
                    }))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_left()
                            .overflow_hidden()
                            .child(
                                Label::new(title)
                                    .size(LabelSize::Small)
                                    .color(crate::ui::tool_status_color(
                                        if active_read {
                                            Color::Accent
                                        } else {
                                            Color::Muted
                                        },
                                        cx,
                                    ))
                                    .when(command, |label| label.buffer_font(cx))
                                    .single_line()
                                    .truncate(),
                            ),
                    )
                    .when_else(
                        active_read,
                        |row| {
                            row.child(
                                Icon::new(IconName::AgentActivity)
                                    .size(IconSize::XSmall)
                                    .color(Color::Accent),
                            )
                        },
                        |header| {
                            header.child(row.indicators(
                                self.entry_view_state.read(cx).tool_start_time(index),
                                cx,
                            ))
                        },
                    )
                    .child(
                        Icon::new(if row.expanded {
                            IconName::ChevronDown
                        } else {
                            IconName::ChevronRight
                        })
                        .size(IconSize::XSmall)
                        .color(crate::ui::tool_status_color(Color::Muted, cx)),
                    ),
            )
            .on_click(cx.listener(move |this, _, window, cx| {
                if this.timeline_call(index, &id, cx).is_some() {
                    this.toggle_tool_details(index, &id, window, cx);
                }
            }));
        h_flex()
            .w_full()
            .min_w_0()
            .gap_1()
            .child(
                div()
                    .when_else(
                        file_read
                            && matches!(
                                call.status(),
                                ToolCallStatus::InProgress | ToolCallStatus::Completed
                            ),
                        |column| column.w(rems(6.)).flex_none(),
                        |column| column.flex_1(),
                    )
                    .min_w_0()
                    .debug_selector(move || format!("tool-toggle-{index}"))
                    .child(button),
            )
            .when_some(location, |header, (path, line)| {
                header.child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .child(self.timeline_file_button(row, 0, path, line, None, cx)),
                )
            })
            .when(call.can_cancel(), |header| {
                let id = call.id.clone();
                header.child(
                    IconButton::new(("stop-tool-call", index), IconName::Stop)
                        .tab_index(0isize)
                        .aria_label(ui::t("Stop Tool Call"))
                        .tooltip(Tooltip::text(ui::t("Stop Tool Call")))
                        .icon_size(IconSize::Small)
                        .icon_color(Color::Error)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if this
                                .timeline_call(index, &id, cx)
                                .is_some_and(ToolCall::can_cancel)
                            {
                                this.cancel_tool_call(id.clone(), cx);
                            }
                        })),
                )
            })
    }

    fn timeline_call<'a>(
        &self,
        index: usize,
        id: &acp_v2::ToolCallId,
        cx: &'a App,
    ) -> Option<&'a ToolCall> {
        match self.thread.read(cx).entries().get(index)? {
            AgentThreadEntry::ToolCall(call) if call.id == *id => Some(call),
            _ => None,
        }
    }

    fn timeline_file_button(
        &self,
        row: &TimelineTool<'_>,
        file_ix: usize,
        file: PathBuf,
        line: Option<u32>,
        hunk: Option<usize>,
        cx: &Context<Self>,
    ) -> Div {
        let index = row.index;
        let id = row.call.id.clone();
        let revision = row.facts.and_then(|tool| tool.patch_revision);
        let native = row.provider.is_some();
        let expected = native.then(|| self.timeline_target(&file, cx)).flatten();
        let available = !native || expected.is_some();
        let path = file.display().to_string();
        let label = file
            .file_name()
            .and_then(|file| file.to_str())
            .unwrap_or(&path);
        let label = match (line, hunk) {
            (Some(line), Some(_)) => format!("{path}:{line}"),
            (Some(line), _) => format!("{label}:{line}"),
            _ => label.to_owned(),
        };
        let key = if let Some(hunk) = hunk {
            format!("tool-hunk-{index}-{file_ix}-{hunk}")
        } else {
            format!("tool-file-{index}-{file_ix}")
        };
        let action = if available {
            ui::t("Go to File")
        } else {
            ui::t("File unavailable in this worktree")
        };
        div()
            .w_full()
            .min_w_0()
            .debug_selector({
                let key = key.clone();
                move || key.clone()
            })
            .child(
                ButtonLike::new(key)
                    .full_width()
                    .tab_index(0isize)
                    .disabled(!available)
                    .aria_label(format!("{action} · {path}"))
                    .tooltip(move |_, cx| Tooltip::with_meta(action, None, path.clone(), cx))
                    .child(
                        div()
                            .w_full()
                            .min_w_0()
                            .text_left()
                            .overflow_hidden()
                            .child(Label::new(label).size(LabelSize::Small).truncate_middle()),
                    )
                    .on_click(cx.listener(move |this, _, window, cx| {
                        let Some(current) = this.timeline_call(index, &id, cx) else {
                            return;
                        };
                        if !native {
                            if current
                                .locations
                                .get(file_ix)
                                .is_some_and(|target| target.path == file && target.line == line)
                            {
                                this.open_tool_call_location(index, file_ix, window, cx);
                            }
                            return;
                        }
                        let matches = if let Some(session) =
                            SessionTools::for_thread(&this.thread, cx)
                        {
                            session.facts.with(|state| {
                                let Some(tool) = state.tool(&id.0) else {
                                    return false;
                                };
                                match revision {
                                    Some(revision) => {
                                        tool.patch_revision == Some(revision)
                                            && tool.changes.get(file_ix).is_some_and(|change| {
                                                Path::new(file_target(change)) == file
                                            })
                                    }
                                    None => native_read_path(tool)
                                        .is_some_and(|path| path == file && tool.read_line == line),
                                }
                            })
                        } else {
                            revision.is_none()
                                && current.locations.get(file_ix).is_some_and(|location| {
                                    location.path == file && location.line == line
                                })
                        };
                        if !matches || this.timeline_target(&file, cx) != expected {
                            return;
                        }
                        if let Some((_, path)) = &expected
                            && let Some(path) = path.to_str()
                        {
                            this.open_diff_location(
                                path,
                                Point::new(line.unwrap_or(1).saturating_sub(1), 0),
                                false,
                                window,
                                cx,
                            );
                        }
                    })),
            )
    }

    fn timeline_files(
        &self,
        row: &TimelineTool<'_>,
        tool: &Tool,
        cx: &Context<Self>,
    ) -> impl IntoElement + use<> {
        let limit = if row.expanded { usize::MAX } else { 3 };
        v_flex()
            .id(("edit-targets", row.index))
            .min_w_0()
            .max_h_32()
            .overflow_y_scroll()
            .children(
                tool.changes
                    .iter()
                    .take(limit)
                    .enumerate()
                    .map(|(file_ix, file)| {
                        let patch = tool_summary::patch_summary(&file.operation, &file.patch);
                        let line = patch.hunks.first().and_then(|hunk| hunk.line);
                        h_flex()
                            .w_full()
                            .min_w_0()
                            .gap_1()
                            .px_1()
                            .child(
                                Label::new(file_action(file))
                                    .size(LabelSize::Small)
                                    .color(crate::ui::tool_status_color(Color::Muted, cx)),
                            )
                            .child(div().flex_1().min_w_0().child(self.timeline_file_button(
                                row,
                                file_ix,
                                file_target(file).into(),
                                line,
                                None,
                                cx,
                            )))
                            .when_some(patch.counts, |line, (added, removed)| {
                                line.child(
                                    DiffStat::new(("file-stat", file_ix), added, removed)
                                        .on_background(cx.theme().colors().panel_background),
                                )
                            })
                            .when(patch.binary, |line| {
                                line.child(
                                    Label::new(ui::t("Binary file"))
                                        .size(LabelSize::XSmall)
                                        .color(crate::ui::tool_status_color(Color::Muted, cx)),
                                )
                            })
                    }),
            )
            .when(tool.changes.len() > limit, |files| {
                files.child(
                    Label::new(format!("+{}", tool.changes.len() - limit))
                        .size(LabelSize::Small)
                        .color(crate::ui::tool_status_color(Color::Muted, cx)),
                )
            })
    }

    fn timeline_patch(&self, row: &TimelineTool<'_>, tool: &Tool, cx: &Context<Self>) -> Div {
        let index = row.index;
        let id = row.call.id.clone();
        let revision = tool.patch_revision;
        let mut details = v_flex().w_full().min_w_0().gap_1().child(
            div()
                .debug_selector(move || format!("tool-review-{index}"))
                .child(
                    Button::new(("review-patch", index), ui::t("Review Changes"))
                        .tab_index(0isize)
                        .label_size(LabelSize::Small)
                        .start_icon(Icon::new(IconName::FileDiff).size(IconSize::Small))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            if let Some(text) =
                                this.timeline_patch_text(index, &id, revision, None, cx)
                            {
                                this.open_timeline_text(
                                    ui::t("Review Changes"),
                                    text,
                                    Preview::Patch,
                                    window,
                                    cx,
                                );
                            }
                        })),
                ),
        );
        for (file_ix, file) in tool.changes.iter().take(24).enumerate() {
            let patch = tool_summary::patch_summary(&file.operation, &file.patch);
            let target = file_target(file);
            if file.destination.is_some() || patch.hunks.is_empty() {
                let label = match &file.destination {
                    Some(to) => format!("{} → {to}", file.path),
                    None => file.path.clone(),
                };
                details = details.child(output_scroll(("change-path", file_ix), label, cx));
            }
            for (hunk_ix, hunk) in patch.hunks.iter().enumerate() {
                let id = row.call.id.clone();
                let quote = ui::t("Quote in draft");
                let quote_id = format!("tool-quote-{index}-{file_ix}-{hunk_ix}");
                let excerpt = hunk
                    .text
                    .get(..hunk.text.floor_char_boundary(8192.min(hunk.text.len())))
                    .unwrap_or_default();
                let lines = excerpt.lines().take(16);
                let cut = excerpt.len() < hunk.text.len() || excerpt.lines().nth(16).is_some();
                let header = h_flex()
                    .min_w_0()
                    .w_full()
                    .gap_1()
                    .child(div().flex_1().min_w_0().child(self.timeline_file_button(
                        row,
                        file_ix,
                        target.into(),
                        hunk.line,
                        Some(hunk_ix),
                        cx,
                    )))
                    .child(
                        div()
                            .debug_selector({
                                let quote_id = quote_id.clone();
                                move || quote_id.clone()
                            })
                            .child(
                                IconButton::new(quote_id, IconName::ArrowDown)
                                    .tab_index(0isize)
                                    .aria_label(quote)
                                    .tooltip(Tooltip::text(quote))
                                    .icon_size(IconSize::Small)
                                    .icon_color(Color::Muted)
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        if let Some(text) = this.timeline_patch_text(
                                            index,
                                            &id,
                                            revision,
                                            Some((file_ix, hunk_ix)),
                                            cx,
                                        ) {
                                            this.quote_into_draft(&text, window, cx);
                                        }
                                    })),
                            ),
                    );
                let diff = div()
                    .id(format!("patch-body-{file_ix}-{hunk_ix}"))
                    .flex()
                    .min_w_0()
                    .w_full()
                    .overflow_x_scroll()
                    .restrict_scroll_to_axis()
                    .whitespace_nowrap()
                    .child(
                        v_flex()
                            .flex_none()
                            .min_w_full()
                            .children(lines.map(|line| {
                                let color = match line.as_bytes().first() {
                                    Some(b'+') => Color::Success,
                                    Some(b'-') => Color::Error,
                                    Some(b'@') => Color::Muted,
                                    _ => Color::Default,
                                };
                                Label::new(line.to_owned())
                                    .buffer_font(cx)
                                    .size(LabelSize::Small)
                                    .color(color)
                            })),
                    );
                details = details.child(header).child(diff).when(cut, |details| {
                    details.child(
                        Label::new(ui::t("Diff preview shortened"))
                            .size(LabelSize::XSmall)
                            .color(crate::ui::tool_status_color(Color::Muted, cx)),
                    )
                });
            }
            if patch.truncated {
                details = details.child(
                    Label::new(ui::t("Diff preview shortened"))
                        .size(LabelSize::XSmall)
                        .color(crate::ui::tool_status_color(Color::Muted, cx)),
                );
            }
        }
        details.when(tool.changes.len() > 24, |details| {
            details.child(
                Label::new(ui::t("Diff preview shortened"))
                    .size(LabelSize::XSmall)
                    .color(crate::ui::tool_status_color(Color::Muted, cx)),
            )
        })
    }

    fn timeline_patch_text(
        &self,
        index: usize,
        id: &acp_v2::ToolCallId,
        revision: Option<u64>,
        hunk: Option<(usize, usize)>,
        cx: &App,
    ) -> Option<String> {
        self.timeline_call(index, id, cx)?;
        SessionTools::for_thread(&self.thread, cx)?
            .facts
            .with(|state| {
                let tool = state.tool(&id.0)?;
                if revision.is_none() || tool.patch_revision != revision {
                    return None;
                }
                if let Some((file_ix, hunk_ix)) = hunk {
                    let file = tool.changes.get(file_ix)?;
                    let summary = tool_summary::patch_summary(&file.operation, &file.patch);
                    let target = file_target(file);
                    let hunk = summary.hunks.get(hunk_ix)?;
                    return Some(format!("{target}\n{}", hunk.text));
                }
                Some(
                    tool.changes
                        .iter()
                        .map(|change| {
                            let target = match &change.destination {
                                Some(to) => format!("{} → {to}", change.path),
                                None => change.path.clone(),
                            };
                            format!("{} · {target}\n{}", file_action(change), change.patch)
                        })
                        .join("\n\n"),
                )
            })
    }

    fn timeline_output_actions(&self, row: &TimelineTool<'_>, cx: &Context<Self>) -> Div {
        let index = row.index;
        let id = row.call.id.clone();
        let open_id = id.clone();
        let command = row.command();
        let failed = command && row.call.status() == ToolCallStatus::Failed;
        let title = if command {
            ui::t("Combined output")
        } else {
            ui::t("Output")
        };
        let copy = ui::t("Copy Output");
        let open = ui::t("Open full output");
        h_flex()
            .min_w_0()
            .w_full()
            .gap_1()
            .child(
                div().flex_1().min_w_0().child(
                    Label::new(title)
                        .size(LabelSize::XSmall)
                        .color(crate::ui::tool_status_color(Color::Muted, cx))
                        .truncate(),
                ),
            )
            .child(
                div()
                    .debug_selector(move || format!("tool-open-output-{index}"))
                    .child(
                        IconButton::new(("open-output", index), IconName::ArrowUpRight)
                            .aria_label(open)
                            .tooltip(Tooltip::text(open))
                            .icon_size(IconSize::Small)
                            .icon_color(Color::Muted)
                            .tab_index(0isize)
                            .on_click(cx.listener(move |this, _, window, cx| {
                                if let Some(text) =
                                    this.timeline_output_text(index, &open_id, command, cx)
                                {
                                    let preview = if failed {
                                        Preview::FailedCommand
                                    } else {
                                        Preview::Output
                                    };
                                    this.open_timeline_text(title, text, preview, window, cx);
                                }
                            })),
                    ),
            )
            .child(
                div()
                    .debug_selector(move || format!("tool-copy-output-{index}"))
                    .child(
                        IconButton::new(("copy-output", index), IconName::Copy)
                            .aria_label(copy)
                            .tooltip(Tooltip::text(copy))
                            .icon_size(IconSize::Small)
                            .icon_color(Color::Muted)
                            .tab_index(0isize)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if let Some(text) =
                                    this.timeline_output_text(index, &id, command, cx)
                                {
                                    cx.write_to_clipboard(ClipboardItem::new_string(text));
                                }
                            })),
                    ),
            )
    }

    fn timeline_output_text(
        &self,
        index: usize,
        id: &acp_v2::ToolCallId,
        command: bool,
        cx: &App,
    ) -> Option<String> {
        let call = self.timeline_call(index, id, cx)?;
        if command
            && let Some(output) = SessionTools::for_thread(&self.thread, cx).and_then(|session| {
                session
                    .facts
                    .with(|state| state.tool(&id.0)?.output.clone())
            })
        {
            return Some(tool_summary::plain_output(&output).into_owned());
        }
        let text = call
            .content()
            .iter()
            .filter_map(|content| content.text_content(cx))
            .join("\n");
        if command {
            Some(tool_summary::plain_output(&text).into_owned())
        } else {
            Some(text)
        }
    }

    fn open_timeline_text(
        &self,
        title: &'static str,
        text: String,
        preview: Preview,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let workspace = self.workspace.clone();
        window.defer(cx, move |window, cx| {
            workspace
                .update(cx, |workspace, cx| {
                    let error = matches!(preview, Preview::FailedCommand)
                        .then(|| tool_summary::error_row(&text))
                        .flatten();
                    let buffer = cx.new(|cx| Buffer::local(text, cx));
                    if matches!(preview, Preview::Patch) {
                        let languages = workspace.project().read(cx).languages().clone();
                        let buffer = buffer.downgrade();
                        cx.spawn(async move |_, cx| {
                            if let Ok(language) = languages.language_for_name("Diff").await {
                                buffer
                                    .update(cx, |buffer, cx| {
                                        buffer.set_language(Some(language), cx)
                                    })
                                    .log_err();
                            }
                        })
                        .detach();
                    }
                    let editor = cx.new(|cx| {
                        let mut editor = Editor::for_buffer(buffer, None, window, cx);
                        editor.set_read_only(true);
                        if let Some(row) = error {
                            editor.go_to_singleton_buffer_point(Point::new(row, 0), window, cx);
                            editor.request_autoscroll(Autoscroll::center(), cx);
                        }
                        editor
                            .buffer()
                            .update(cx, |buffer, cx| buffer.set_title(title.to_owned(), cx));
                        editor
                    });
                    workspace.add_item_to_active_pane(Box::new(editor), None, true, window, cx);
                })
                .log_err();
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_client_protocol::v1::schema as acp;
    use serde_json::json;
    use util::path;

    #[gpui::test]
    async fn timeline_file_and_details_have_separate_targets(cx: &mut gpui::TestAppContext) {
        crate::conversation_view::tests::init_test(cx);
        cx.update(|cx| {
            agent::ThreadStore::init_global(cx);
            LanguageModelRegistry::test(cx);
        });
        let fs = fs::FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/project"),
            json!({"notes.txt":"first\nsecond\nthird"}),
        )
        .await;
        let project = Project::test(fs, [path!("/project").as_ref()], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
        cx.simulate_resize(gpui::size(px(1200.), px(840.)));
        let workspace = multi_workspace.read_with(cx, |workspace, _| workspace.workspace().clone());
        let panel = workspace.update_in(cx, |workspace, window, cx| {
            let panel = cx.new(|cx| AgentPanel::new(workspace, window, cx));
            workspace.add_panel(panel.clone(), window, cx);
            workspace.focus_panel::<AgentPanel>(window, cx);
            panel
        });
        let connection = acp_thread::StubAgentConnection::new();
        crate::test_support::open_thread_with_connection(&panel, connection.clone(), cx);
        let session = crate::test_support::active_session_id(&panel, cx);
        cx.update(|_, cx| {
            connection.send_update(
                session,
                acp::SessionUpdate::ToolCall(
                    acp::ToolCall::new("read", "Read")
                        .kind(acp::ToolKind::Read)
                        .status(acp::ToolCallStatus::Completed)
                        .locations(vec![
                            acp::ToolCallLocation::new(path!("/project/notes.txt")).line(2),
                        ])
                        .raw_output(
                            json!({"message":"visible","nested":[{"api_key":"synthetic-secret"}]}),
                        ),
                ),
                cx,
            );
        });
        cx.run_until_parked();
        let click = |target: &'static str, cx: &mut gpui::VisualTestContext| {
            let bounds = cx
                .debug_bounds(target)
                .unwrap_or_else(|| panic!("missing {target}"));
            cx.simulate_click(bounds.center(), Default::default());
            cx.run_until_parked();
        };
        assert!(cx.debug_bounds("tool-details-0").is_none());
        click("tool-toggle-0", cx);
        assert!(cx.debug_bounds("tool-details-0").is_some());
        click("tool-copy-output-0", cx);
        let clipboard = cx
            .update(|_, cx| cx.read_from_clipboard().and_then(|item| item.text()))
            .expect("copied result");
        assert!(clipboard.contains("visible"));
        assert!(!clipboard.contains("synthetic-secret"));
        click("tool-open-output-0", cx);
        let output = workspace.read_with(cx, |workspace, cx| {
            workspace
                .active_item(cx)
                .expect("full output")
                .downcast::<Editor>()
                .expect("editor")
        });
        output.read_with(cx, |editor, cx| {
            assert!(editor.read_only(cx));
            assert_eq!(editor.text(cx), clipboard);
        });
        click("tool-file-0-0", cx);
        assert!(cx.debug_bounds("tool-details-0").is_some());
        let editor = workspace.read_with(cx, |workspace, cx| {
            workspace
                .active_item(cx)
                .expect("file")
                .downcast::<Editor>()
                .expect("editor")
        });
        editor.update_in(cx, |editor, window, cx| {
            let snapshot = editor.snapshot(window, cx);
            assert_eq!(
                editor.selections.newest::<Point>(&snapshot).head(),
                Point::new(1, 0)
            );
        });
    }
}
