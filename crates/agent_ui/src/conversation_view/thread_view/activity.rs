use super::*;
use crate::entry_view_state::EntryViewState;
use std::ops::Range;

const BATCH_SIZE: usize = 3;

#[derive(Default)]
pub(in crate::conversation_view) struct ActivityHistory {
    groups: Vec<ActivityGroup>,
    open: HashMap<acp_v2::ToolCallId, bool>,
    dirty_from: Option<usize>,
    restored_at_len: Option<usize>,
    last_state: Option<(usize, bool, bool)>,
}

#[derive(PartialEq)]
struct ActivityGroup {
    range: Range<usize>,
    first_tool: acp_v2::ToolCallId,
    counts: ActivityCounts,
    expanded: bool,
    includes_progress: bool,
}

#[derive(Default, PartialEq)]
struct ActivityCounts {
    reads: usize,
    searches: usize,
    edits: usize,
    commands: usize,
    other: usize,
}

impl ActivityCounts {
    fn record(&mut self, kind: &acp_v2::ToolKind) {
        match kind {
            acp_v2::ToolKind::Read | acp_v2::ToolKind::Fetch => self.reads += 1,
            acp_v2::ToolKind::Search => self.searches += 1,
            acp_v2::ToolKind::Edit => self.edits += 1,
            acp_v2::ToolKind::Execute => self.commands += 1,
            _ => self.other += 1,
        }
    }

    fn total_label(&self) -> String {
        let total = self.reads + self.searches + self.edits + self.commands + self.other;
        if total == 1 {
            ui::t("1 tool call").into()
        } else {
            ui::t("{} tool calls").replace("{}", &total.to_string())
        }
    }

    fn label(&self) -> String {
        let generic = self.reads + self.searches + self.edits + self.commands == 0;
        [
            (self.reads, ui::t("1 read"), ui::t("{} reads")),
            (self.searches, ui::t("1 search"), ui::t("{} searches")),
            (self.edits, ui::t("1 edit"), ui::t("{} edits")),
            (self.commands, ui::t("1 command"), ui::t("{} commands")),
            if generic {
                (self.other, ui::t("1 tool call"), ui::t("{} tool calls"))
            } else {
                (
                    self.other,
                    ui::t("1 other action"),
                    ui::t("{} other actions"),
                )
            },
        ]
        .into_iter()
        .filter_map(|(count, one, many)| match count {
            0 => None,
            1 => Some(one.to_owned()),
            _ => Some(many.replace("{}", &count.to_string())),
        })
        .join(" · ")
    }
}

fn elapsed_label(duration: Duration) -> String {
    let seconds = duration.as_secs();
    let time = [
        (seconds / 3600, ui::t("{}h")),
        (seconds / 60 % 60, ui::t("{}m")),
        (seconds % 60, ui::t("{}s")),
    ]
    .into_iter()
    .filter(|(value, _)| *value > 0)
    .map(|(value, unit)| unit.replace("{}", &value.to_string()))
    .join(" ");
    ui::t("Worked for {}").replace("{}", &time)
}

impl ActivityHistory {
    pub(super) fn reveal(&mut self, index: usize) {
        if let Some(group) = self.group(index) {
            let first = group.range.start;
            self.open.insert(group.first_tool.clone(), true);
            self.invalidate(first);
        }
    }

    pub(in crate::conversation_view) fn invalidate(&mut self, index: usize) {
        self.dirty_from = Some(self.dirty_from.map_or(index, |first| first.min(index)));
    }

    fn group(&self, index: usize) -> Option<&ActivityGroup> {
        let candidate = self
            .groups
            .partition_point(|group| group.range.end <= index);
        self.groups
            .get(candidate)
            .filter(|group| group.range.contains(&index))
    }

    fn update(
        &mut self,
        thread: &AcpThread,
        state: &EntryViewState,
        reveal: bool,
        list: &ListState,
        cx: &App,
    ) {
        let entries = thread.entries();
        let idle = thread.status() == ThreadStatus::Idle;
        // A restored view can begin halfway through a step. Preserve that
        // context until the reader returns to the end or starts a new turn.
        let reviewing_history = self.last_state.is_none()
            && thread.ui_scroll_position().is_some()
            && !list.is_following_tail();
        if reviewing_history {
            self.restored_at_len = Some(entries.len());
        } else if self.restored_at_len != Some(entries.len()) || list.is_following_tail() {
            self.restored_at_len = None;
        }
        let reveal = reveal || self.restored_at_len.is_some();
        let current = (entries.len(), idle, reveal);
        let old = self.last_state.replace(current);
        let mut from = self.dirty_from.take();
        if let Some((len, previous, was_revealed)) = old {
            if len != entries.len() || previous != idle {
                from = Some(from.unwrap_or(len).min(len));
            }
            if was_revealed != reveal {
                from = Some(0);
            }
        } else {
            from = Some(0);
        }
        let Some(from) = from else { return };

        // A late keyed update can change the end of an earlier turn. Revisit its
        // whole prefix, but don't walk older turns on every streamed token.
        let start = entries[..from.min(entries.len())]
            .iter()
            .rposition(|entry| matches!(entry, AgentThreadEntry::UserMessage(_)))
            .map_or(0, |index| index + 1);
        let keep = self
            .groups
            .partition_point(|group| group.range.end <= start);
        let mut groups = Vec::new();
        if !reveal {
            let awaiting_permission = thread
                .pending_permission_requests()
                .filter_map(|request| {
                    ThreadView::permission_tool_call(thread, request.generic_request()?)
                        .map(|(_, tool)| &tool.id)
                })
                .collect::<HashSet<_>>();
            let mut offset = start;
            for turn in
                entries[start..].split(|entry| matches!(entry, AgentThreadEntry::UserMessage(_)))
            {
                let complete = offset + turn.len() < entries.len() || idle;
                let mut first = offset;
                for segment in turn.split(|entry| !can_group(entry, &awaiting_permission, cx)) {
                    let end = first + segment.len();
                    let homogeneous = segment.iter().filter_map(tool_family).all_equal();
                    let has_answer = complete
                        && homogeneous
                        && segment.last().is_some_and(|entry| is_answer(entry, cx));
                    if has_answer {
                        if let Some(last_tool) = segment.iter().rposition(is_tool) {
                            self.add_group(
                                &mut groups,
                                first,
                                &segment[..=last_tool],
                                true,
                                state,
                                cx,
                            );
                        }
                    } else {
                        let mut run_start = first;
                        for run in
                            segment.chunk_by(|left, right| tool_family(left) == tool_family(right))
                        {
                            // A batch of located reads without inline output is already
                            // complete. Holding the last file outside the group makes
                            // the count and row height jump when a patch arrives.
                            let file_batch = run.len() >= BATCH_SIZE
                                && run.iter().all(|entry| {
                                    matches!(entry,AgentThreadEntry::ToolCall(tool)
                                    if *tool.kind()==acp_v2::ToolKind::Read
                                        && tool.locations.len()==1
                                        && tool.content().is_empty()
                                        && tool.raw_output.is_none())
                                });
                            let keep_last =
                                !file_batch && run_start + run.len() == offset + turn.len();
                            let count = run.len().saturating_sub(usize::from(keep_last));
                            if run.first().is_some_and(is_tool) && count >= BATCH_SIZE {
                                self.add_group(
                                    &mut groups,
                                    run_start,
                                    &run[..count],
                                    false,
                                    state,
                                    cx,
                                );
                            }
                            run_start += run.len();
                        }
                    }
                    first = end + 1;
                }
                offset += turn.len() + 1;
            }
        }
        if self.groups[keep..] != groups {
            self.groups.truncate(keep);
            self.groups.extend(groups);
            let end = entries.len().min(list.item_count());
            if start < end {
                list.remeasure_items(start..end);
            }
        }
    }

    fn add_group(
        &self,
        groups: &mut Vec<ActivityGroup>,
        start: usize,
        entries: &[AgentThreadEntry],
        includes_progress: bool,
        state: &EntryViewState,
        cx: &App,
    ) {
        let mut counts = ActivityCounts::default();
        let mut first = None;
        for entry in entries {
            if let AgentThreadEntry::ToolCall(tool) = entry {
                first.get_or_insert(&tool.id);
                counts.record(tool.kind());
            }
        }
        let Some(id) = first else { return };
        groups.push(ActivityGroup {
            range: start..start + entries.len(),
            first_tool: id.clone(),
            counts,
            expanded: self.open.get(id).copied().unwrap_or_else(|| {
                entries
                    .iter()
                    .enumerate()
                    .any(|(offset, entry)| match entry {
                        AgentThreadEntry::ToolCall(tool) => {
                            state.is_tool_call_expanded(&tool.id)
                                || self.open.get(&tool.id) == Some(&true)
                        }
                        AgentThreadEntry::AssistantMessage(message) => message
                            .chunks
                            .iter()
                            .enumerate()
                            .any(|(chunk_index, chunk)| {
                                matches!(chunk, AssistantMessageChunk::Thought { .. })
                                    && state
                                        .thinking_block_state((start + offset, chunk_index), cx)
                                        .0
                            }),
                        _ => false,
                    })
            }),
            includes_progress,
        });
    }
}

fn tool_family(entry: &AgentThreadEntry) -> Option<&acp_v2::ToolKind> {
    match entry {
        AgentThreadEntry::ToolCall(tool) => Some(tool.kind()),
        _ => None,
    }
}

fn is_tool(entry: &AgentThreadEntry) -> bool {
    matches!(entry, AgentThreadEntry::ToolCall(_))
}

fn is_answer(entry: &AgentThreadEntry, cx: &App) -> bool {
    matches!(entry, AgentThreadEntry::AssistantMessage(message) if message.chunks.iter().any(|chunk|
        matches!(chunk, AssistantMessageChunk::Message { block, .. } if block.visible_content(cx))))
}

fn can_group(
    entry: &AgentThreadEntry,
    awaiting_permission: &HashSet<&acp_v2::ToolCallId>,
    cx: &App,
) -> bool {
    match entry {
        AgentThreadEntry::AssistantMessage(message) => {
            !message.indented
                && !message.is_subagent_output
                && message.chunks.iter().all(|chunk| match chunk {
                    AssistantMessageChunk::Message { block, .. } => {
                        block.blocks().all(|block| block.markdown().is_some())
                    }
                    AssistantMessageChunk::Thought { .. } => true,
                })
        }
        AgentThreadEntry::ToolCall(tool) => {
            tool.status() == ToolCallStatus::Completed
                && matches!(
                    tool.kind(),
                    acp_v2::ToolKind::Read | acp_v2::ToolKind::Search
                )
                && !tool
                    .content()
                    .iter()
                    .any(|content| content.image().is_some())
                && tool.diffs().next().is_none()
                && tool.sandbox_authorization_details.is_none()
                && tool.sandbox_fallback_authorization_details.is_none()
                && !awaiting_permission.contains(&tool.id)
                && !tool.is_subagent()
                && tool.sandbox_not_applied.is_none()
                && tool.terminals().all(|terminal| {
                    terminal.read(cx).output().is_some_and(|output| {
                        output.exit_status.exit_code == Some(0)
                            && output.exit_status.signal.is_none()
                            && output.original_content_len <= output.content.len()
                    })
                })
                && !tool
                    .content()
                    .iter()
                    .any(|content| matches!(content, ToolCallContent::SessionReference(_)))
        }
        AgentThreadEntry::UserMessage(_)
        | AgentThreadEntry::SessionMessage(_)
        | AgentThreadEntry::Elicitation(_)
        | AgentThreadEntry::ContextCompaction(_) => false,
    }
}

// ACP locations may identify a line or a whole batch of unrelated targets.
// A single explicit file on a completed read/edit can be counted unambiguously.
fn reported_file(
    status: ToolCallStatus,
    locations: &[acp_thread::ToolCallLocation],
) -> Option<&std::path::Path> {
    let [location] = locations else { return None };
    let path = location.path.as_path();
    (status == ToolCallStatus::Completed
        && path.file_name().is_some()
        && !path
            .components()
            .any(|part| part == std::path::Component::ParentDir))
    .then_some(path)
}

fn command_outcome(
    status: agent_servers::session::ToolState,
    exit: Option<i64>,
) -> (String, Color) {
    use agent_servers::session::ToolState;
    let (text, color) = match status {
        ToolState::Declined => (ui::t("Rejected"), Color::Warning),
        ToolState::Cancelled => (ui::t("Interrupted"), Color::Warning),
        ToolState::Failed => (ui::t("Failed"), Color::Error),
        ToolState::Succeeded => (ui::t("Completed"), Color::Muted),
        ToolState::Running => (ui::t("Running"), Color::Accent),
    };
    match exit {
        Some(code) if code != 0 => (format!("{} {code}", ui::t("Exit code")), Color::Error),
        Some(0) if status == ToolState::Succeeded => {
            (format!("{} 0", ui::t("Exit code")), Color::Muted)
        }
        _ => (text.into(), color),
    }
}

impl ThreadView {
    pub(super) fn sync_activity(&mut self, cx: &App) {
        self.activity.update(
            self.thread.read(cx),
            self.entry_view_state.read(cx),
            self.thread_search_visible || self.editing_message.is_some(),
            &self.list_state,
            cx,
        );
    }

    pub(super) fn render_turn_result(
        &self,
        start: usize,
        end: usize,
        cx: &Context<Self>,
    ) -> Option<Div> {
        use agent_servers::session::{ToolKind, ToolState};
        let thread = self.thread.read(cx);
        if !matches!(thread.entries().get(end),Some(AgentThreadEntry::AssistantMessage(message)) if !message.is_subagent_output && !message.indented)
        {
            return None;
        }
        let entries = thread.entries().get(start..end)?;
        if !entries.iter().any(|entry| matches!(entry, AgentThreadEntry::ToolCall(tool) if matches!(*tool.kind(), acp_v2::ToolKind::Edit | acp_v2::ToolKind::Execute))) {
            return None;
        }
        let (patches, count, commands) =
            if let Some(tools) = agent_servers::SessionTools::for_thread(&self.thread, cx) {
                tools.facts.with(|facts| {
                    let mut changes = HashSet::default();
                    let mut seen = HashSet::default();
                    let mut patches = Vec::new();
                    let mut commands = Vec::new();
                    for (offset, entry) in entries.iter().enumerate() {
                        let AgentThreadEntry::ToolCall(call) = entry else {
                            continue;
                        };
                        let Some(tool) = facts.tool(call.id.0.as_ref()) else {
                            continue;
                        };
                        if !seen.insert(&call.id) || tool.status == ToolState::Running {
                            continue;
                        }
                        if tool.status == ToolState::Succeeded && !tool.changes.is_empty() {
                            for change in &tool.changes {
                                changes.insert(change.destination.as_ref().unwrap_or(&change.path));
                            }
                            patches.push((start + offset, call.id.clone()));
                        }
                        if tool.kind == ToolKind::Command {
                            // Distinct attempts, even for an identical command, can have different results.
                            commands.push((
                                start + offset,
                                call.id.clone(),
                                command_outcome(tool.status, tool.exit_code),
                                util::redact::redact_command(&tool.title),
                            ));
                        }
                    }
                    (patches, changes.len(), commands)
                })
            } else if thread.connection().protocol_version().is_some() {
                let mut changes = HashSet::default();
                let mut patches = Vec::new();
                let mut commands = Vec::new();
                for (offset, entry) in entries.iter().enumerate() {
                    let AgentThreadEntry::ToolCall(call) = entry else {
                        continue;
                    };
                    match call.kind() {
                        acp_v2::ToolKind::Edit if !call.content().is_empty() => {
                            if let Some(path) = reported_file(call.status(), &call.locations) {
                                changes.insert(path);
                                patches.push((start + offset, call.id.clone()));
                            }
                        }
                        acp_v2::ToolKind::Execute => {
                            let status = match call.status() {
                                ToolCallStatus::Completed => ToolState::Succeeded,
                                ToolCallStatus::Failed => ToolState::Failed,
                                ToolCallStatus::Rejected => ToolState::Declined,
                                ToolCallStatus::Canceled => ToolState::Cancelled,
                                _ => continue,
                            };
                            // Text returned by a terminal is not an authoritative exit status.
                            commands.push((
                                start + offset,
                                call.id.clone(),
                                command_outcome(status, None),
                                util::redact::redact_command(call.label.read(cx).source()),
                            ));
                        }
                        _ => {}
                    }
                }
                (patches, changes.len(), commands)
            } else {
                return None;
            };
        if patches.is_empty() && commands.is_empty() {
            return None;
        }
        let reveal = |targets: Vec<(usize, acp_v2::ToolCallId)>| {
            cx.listener(move |this,_:&gpui::ClickEvent,_,cx| {
                let Some((index,_)) = targets.first() else {return};
                if targets.iter().any(|(index,id)|!matches!(this.thread.read(cx).entries().get(*index), Some(AgentThreadEntry::ToolCall(current)) if current.id == *id)) {
                    return;
                }
                for (position,_) in &targets {
                    this.activity.reveal(*position);
                }
                this.entry_view_state.update(cx,|state,_| {
                    for (_,id) in &targets {
                        state.expand_tool_call(id.clone());
                    }
                });
                this.scroll_to_entry(*index,cx);
            })
        };
        let label = if count == 1 {
            ui::t("Review 1 file").to_owned()
        } else {
            ui::t("Review {count} files").replace("{count}", &count.to_string())
        };
        let has_commands = !commands.is_empty();
        Some(
            div()
                .w_full()
                .min_w_0()
                .px_4()
                .debug_selector(|| "agent-turn-result".into())
                .child(
                    h_flex()
                        .id(("turn-results", end))
                        .w_full()
                        .min_w_0()
                        .gap_1()
                        .flex_wrap()
                        .max_h_24()
                        .overflow_y_scroll()
                        .children(
                            commands
                                .into_iter()
                                .map(|(index, id, (text, color), title)| {
                                    Button::new(("command-result", index), text)
                                        .label_size(LabelSize::Small)
                                        .tab_index(0isize)
                                        .start_icon(
                                            Icon::new(IconName::Terminal).size(IconSize::Small),
                                        )
                                        .color(crate::ui::tool_status_color(color, cx))
                                        .tooltip(Tooltip::text(title))
                                        .on_click(reveal(vec![(index, id)]))
                                }),
                        )
                        .child(
                            Button::new(
                                ("turn-checks", end),
                                if has_commands {
                                    ui::t("No test report")
                                } else {
                                    ui::t("No checks reported")
                                },
                            )
                            .tab_index(0isize)
                            .label_size(LabelSize::Small)
                            .color(crate::ui::tool_status_color(Color::Muted, cx))
                            .tooltip(Tooltip::text(PromptLocalCommand::Test.label()))
                            .on_click(cx.listener(
                                |this, _, window, cx| {
                                    this.toggle_checks(PromptLocalCommand::Test, window, cx)
                                },
                            )),
                        )
                        .when(count > 0, |row| {
                            row.child(
                                Button::new(("review-turn", end), label)
                                    .label_size(LabelSize::Small)
                                    .tab_index(0isize)
                                    .start_icon(Icon::new(IconName::FileDiff).size(IconSize::Small))
                                    .end_icon(
                                        Icon::new(IconName::ChevronRight).size(IconSize::XSmall),
                                    )
                                    .on_click(reveal(patches)),
                            )
                        }),
                ),
        )
    }

    pub(super) fn render_activity_entry(
        &self,
        index: usize,
        entries: &[AgentThreadEntry],
        entry: &AgentThreadEntry,
        content_width: Pixels,
        window: &Window,
        cx: &Context<Self>,
    ) -> AnyElement {
        let Some(group) = self.activity.group(index) else {
            return self.render_entry(index, entries.len(), entry, window, cx);
        };
        let mut row = v_flex().w_full();
        if index == group.range.start {
            let expanded = group.expanded;
            let file_count = (group.counts.reads == group.range.len())
                .then(|| agent_servers::SessionTools::for_thread(&self.thread, cx))
                .flatten()
                .and_then(|tools| {
                    tools.facts.with(|facts| {
                        let mut paths = HashSet::default();
                        for entry in entries.get(group.range.clone())? {
                            let AgentThreadEntry::ToolCall(call) = entry else {
                                return None;
                            };
                            let tool = facts.tool(call.id.0.as_ref())?;
                            if tool.status != agent_servers::session::ToolState::Succeeded {
                                return None;
                            }
                            paths.insert(tool.read_path.as_deref()?);
                        }
                        Some(paths.len())
                    })
                })
                .or_else(|| {
                    if group.counts.reads != group.range.len()
                        || self
                            .thread
                            .read(cx)
                            .connection()
                            .protocol_version()
                            .is_none()
                    {
                        return None;
                    }
                    let mut paths = HashSet::default();
                    for entry in entries.get(group.range.clone())? {
                        let AgentThreadEntry::ToolCall(call) = entry else {
                            return None;
                        };
                        if call.kind() != &acp_v2::ToolKind::Read {
                            return None;
                        }
                        paths.insert(reported_file(call.status(), &call.locations)?);
                    }
                    Some(paths.len())
                });
            let calls = match file_count {
                Some(1) => ui::t("Read 1 file").to_owned(),
                Some(count) => ui::t("Read {count} files").replace("{count}", &count.to_string()),
                None => group.counts.label(),
            };
            let elapsed = (group.includes_progress
                && AgentSettings::get_global(cx).show_turn_stats
                && entries[group.range.end..]
                    .iter()
                    .all(|entry| matches!(entry, AgentThreadEntry::AssistantMessage(_))))
            .then_some(self.turn_fields.last_turn_duration)
            .flatten()
            .filter(|duration| duration.as_secs() > 0);
            let heading = elapsed.map(elapsed_label).or_else(|| {
                group
                    .includes_progress
                    .then(|| ui::t("Activity").to_owned())
            });
            let title = heading
                .as_ref()
                .map_or_else(|| calls.clone(), |heading| format!("{heading} · {calls}"));
            let compact = content_width > px(0.)
                && MessageEditor::transcript_text_width(&title, window, cx)
                    .is_some_and(|width| width + window.rem_size() * 5. > content_width);
            let display = if compact {
                let total = group.counts.total_label();
                match heading {
                    Some(heading) => format!("{heading} · {total}"),
                    None => total,
                }
            } else {
                title.clone()
            };
            let id = group.first_tool.clone();
            let label = if expanded {
                ui::t("Collapse activity")
            } else {
                ui::t("Expand activity")
            };
            row = row.child(
                h_flex().min_w_0().px_4().py_1().child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .debug_selector(move || format!("activity-summary-{index}"))
                        .child(
                            ButtonLike::new(("activity", index))
                                .full_width()
                                .tab_index(0_isize)
                                .aria_expanded(expanded)
                                .aria_label(format!("{label} · {title}"))
                                .when(compact && !expanded, |button| {
                                    button.tooltip(Tooltip::text(calls))
                                })
                                .child(
                                    h_flex()
                                        .w_full()
                                        .min_w_0()
                                        .text_left()
                                        .gap_1p5()
                                        .child(
                                            Icon::new(if expanded || !group.includes_progress {
                                                IconName::AgentTrace
                                            } else {
                                                IconName::Check
                                            })
                                            .size(IconSize::Small)
                                            .color(
                                                if expanded || !group.includes_progress {
                                                    Color::Muted
                                                } else {
                                                    Color::Success
                                                },
                                            ),
                                        )
                                        .child(
                                            div().min_w_0().overflow_hidden().child(
                                                Label::new(display)
                                                    .size(LabelSize::Small)
                                                    .color(crate::ui::tool_status_color(
                                                        Color::Muted,
                                                        cx,
                                                    ))
                                                    .truncate(),
                                            ),
                                        )
                                        .child(
                                            Icon::new(if expanded {
                                                IconName::ChevronDown
                                            } else {
                                                IconName::ChevronRight
                                            })
                                            .size(IconSize::XSmall)
                                            .color(crate::ui::tool_status_color(Color::Muted, cx)),
                                        ),
                                )
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.pause_reading(cx);
                                    this.begin_disclosure(&id, cx);
                                    this.activity.open.insert(id.clone(), !expanded);
                                    this.activity.invalidate(index);
                                    cx.notify();
                                })),
                        ),
                ),
            );
        }
        if group.expanded {
            let detail = div()
                .ml_5()
                .border_l_1()
                .border_color(cx.theme().colors().border_variant)
                .child(self.render_entry(index, entries.len(), entry, window, cx));
            row = row.child(detail);
        }
        row.into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn acp_file_counts_require_one_completed_location_and_never_infer_exit_zero() {
        let location = acp_thread::ToolCallLocation {
            path: "orders.java".into(),
            line: Some(2),
            meta: None,
        };
        let single = std::slice::from_ref(&location);
        assert_eq!(
            reported_file(ToolCallStatus::Completed, single),
            Some(location.path.as_path())
        );
        assert!(reported_file(ToolCallStatus::Failed, single).is_none());
        assert!(reported_file(ToolCallStatus::InProgress, single).is_none());
        assert!(reported_file(ToolCallStatus::Completed, &[]).is_none());
        assert!(reported_file(ToolCallStatus::Completed, &[location.clone(), location]).is_none());
        assert_eq!(
            command_outcome(agent_servers::session::ToolState::Succeeded, None).0,
            ui::t("Completed")
        );
    }

    #[test]
    fn blocks_turn_result_never_infers_a_test_pass_from_exit_zero() {
        use agent_servers::session::ToolState;
        assert_eq!(
            command_outcome(ToolState::Succeeded, Some(0)).0,
            "Exit code 0"
        );
        assert_eq!(command_outcome(ToolState::Failed, Some(0)).0, "Failed");
        assert_eq!(
            command_outcome(ToolState::Failed, Some(17)).0,
            "Exit code 17"
        );
        assert_eq!(command_outcome(ToolState::Declined, None).0, "Rejected");
        assert_eq!(command_outcome(ToolState::Cancelled, None).0, "Interrupted");
    }

    #[test]
    fn test_response_activity_omits_empty_categories_and_uses_real_counts() {
        let mut counts = ActivityCounts::default();
        counts.record(&acp_v2::ToolKind::Read);
        counts.record(&acp_v2::ToolKind::Edit);
        counts.record(&acp_v2::ToolKind::Execute);
        counts.record(&acp_v2::ToolKind::Execute);
        assert_eq!(counts.label(), "1 read · 1 edit · 2 commands");
        assert_eq!(elapsed_label(Duration::from_secs(567)), "Worked for 9m 27s");
    }
}
