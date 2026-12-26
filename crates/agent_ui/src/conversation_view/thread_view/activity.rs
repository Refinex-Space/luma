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
                    let has_answer =
                        complete && segment.last().is_some_and(|entry| is_answer(entry, cx));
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
                        for run in segment.split(|entry| !is_tool(entry)) {
                            // In a tool-only turn the last result is the user's
                            // only outcome. Never put it behind a group.
                            let keep_last = run_start + run.len() == offset + turn.len();
                            let count = run.len().saturating_sub(usize::from(keep_last));
                            if count >= BATCH_SIZE {
                                self.add_group(
                                    &mut groups,
                                    run_start,
                                    &run[..count],
                                    false,
                                    state,
                                    cx,
                                );
                            }
                            run_start += run.len() + 1;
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
                && !(tool.kind() == &acp_v2::ToolKind::Edit && tool.locations.len() > 1)
                && !matches!(
                    tool.kind(),
                    acp_v2::ToolKind::Delete | acp_v2::ToolKind::Move
                )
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
        // Most visible turns are text only. Avoid locking the native snapshot
        // for every completed response on every streamed chunk.
        let entries = self.thread.read(cx).entries().get(start..end)?;
        if !entries.iter().any(|entry| matches!(entry, AgentThreadEntry::ToolCall(tool) if *tool.kind() == acp_v2::ToolKind::Edit)) {
            return None;
        }
        let tools = agent_servers::SessionTools::for_thread(&self.thread, cx)?;
        let (patch, count, result) = tools.facts.with(|facts| {
            let mut changes = HashSet::default();
            let mut patch = None;
            let mut result = None;
            for (offset, entry) in entries.iter().enumerate() {
                let AgentThreadEntry::ToolCall(call) = entry else {
                    continue;
                };
                let Some(tool) = facts.tool(call.id.0.as_ref()) else {
                    continue;
                };
                if tool.status == ToolState::Succeeded && !tool.changes.is_empty() {
                    for change in &tool.changes {
                        changes.insert(change.destination.as_ref().unwrap_or(&change.path));
                    }
                    patch.get_or_insert((start + offset, call.id.clone()));
                }
                if tool.kind == ToolKind::Command
                    && let Some(exit) = tool.exit_code
                {
                    result = Some((start + offset, call.id.clone(), exit, tool.title.clone()));
                }
            }
            (patch, changes.len(), result)
        });
        let (index, id) = patch?;
        let reveal = |index: usize, id: acp_v2::ToolCallId| {
            cx.listener(move |this,_:&gpui::ClickEvent,_,cx| {
                if !matches!(this.thread.read(cx).entries().get(index), Some(AgentThreadEntry::ToolCall(current)) if current.id == id) {
                    return;
                }
                this.activity.reveal(index);
                this.entry_view_state.update(cx,|state,_|state.expand_tool_call(id.clone()));
                this.scroll_to_entry(index,cx);
            })
        };
        let label = if count == 1 {
            ui::t("Review 1 file").to_owned()
        } else {
            ui::t("Review {count} files").replace("{count}", &count.to_string())
        };
        Some(
            h_flex()
                .w_full()
                .min_w_0()
                .px_4()
                .gap_2()
                .flex_wrap()
                .debug_selector(|| "agent-turn-result".into())
                .when_some(result, |row, (index, id, exit, title)| {
                    row.child(
                        Button::new(
                            ("command-result", end),
                            format!("{} {exit}", ui::t("Exit code")),
                        )
                        .label_size(LabelSize::Small)
                        .tab_index(0isize)
                        .start_icon(Icon::new(IconName::Terminal).size(IconSize::Small))
                        .color(if exit == 0 {
                            Color::Success
                        } else {
                            Color::Error
                        })
                        .tooltip(Tooltip::text(title))
                        .on_click(reveal(index, id)),
                    )
                })
                .child(
                    Button::new(("review-turn", end), label)
                        .label_size(LabelSize::Small)
                        .tab_index(0isize)
                        .start_icon(Icon::new(IconName::FileDiff).size(IconSize::Small))
                        .end_icon(Icon::new(IconName::ChevronRight).size(IconSize::XSmall))
                        .on_click(reveal(index, id)),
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
                                                    .color(Color::Muted)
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
                                            .color(Color::Muted),
                                        ),
                                )
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if !expanded && this.list_state.is_following_tail() {
                                        this.list_state.pause_following_tail();
                                    }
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
            row = if !cx.reduce_motion() && index == group.range.start {
                row.child(detail.with_animation(
                    ("activity-reveal", index),
                    Animation::new(Duration::from_millis(150)).with_easing(ease_in_out),
                    |view, progress| view.opacity(0.6 + progress * 0.4),
                ))
            } else {
                row.child(detail)
            };
        }
        row.into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
