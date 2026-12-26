use super::*;
use acp_thread::MessageIdentity;
use agent_servers::session::MessageKind;

fn quoted(text: &str) -> String {
    text.lines().map(|line| format!("> {line}")).join("\n") + "\n\n"
}

fn visible_input(message: &acp_thread::UserMessage) -> Option<String> {
    // Native history can flatten embedded files and unsaved selections into text.
    if message.meta.as_ref().is_some_and(|meta| {
        meta.get("luma.dev/replayed-input") == Some(&serde_json::Value::Bool(true))
    }) {
        return None;
    }
    let text = MessageEditor::without_editor_context(message.content.source_blocks())
        .into_iter()
        .filter_map(|block| match block {
            acp_v2::ContentBlock::Text(text) => Some(text.text),
            _ => None,
        })
        .join("");
    (!text.trim().is_empty()).then_some(text)
}

fn public_response(
    entry: &AgentThreadEntry,
) -> Option<(&[AssistantMessageChunk], acp_thread::MessageContentVersion)> {
    let AgentThreadEntry::AssistantMessage(reply) = entry else {
        return None;
    };
    if reply.is_subagent_output {
        return None;
    }
    reply.chunks.iter().find_map(|chunk| match chunk {
        AssistantMessageChunk::Message { block, .. } => {
            Some((reply.chunks.as_slice(), block.source_version()))
        }
        _ => None,
    })
}

impl ThreadView {
    pub(super) fn response_range_menu(
        &self,
        menu: ContextMenu,
        index: usize,
        cx: &Context<Self>,
    ) -> ContextMenu {
        let entries = self.thread.read(cx).entries();
        let Some((_, version)) = entries.get(index).and_then(public_response) else {
            return menu;
        };
        let view = cx.weak_entity();
        let Some((start, first_version)) = self.response_selection else {
            return menu.entry(ui::t("Choose a message range"), None, move |_, cx| {
                view.update(cx, |this, cx| {
                    this.response_selection = Some((index, version));
                    cx.notify();
                })
                .log_err();
            });
        };
        let mut menu = menu;
        for quote in [false, true] {
            let view = view.clone();
            menu = menu.entry(
                if quote {
                    ui::t("Quote through this reply")
                } else {
                    ui::t("Copy through this reply")
                },
                None,
                move |window, cx| {
                    view.update(cx, |this, cx| {
                        let entries = this.thread.read(cx).entries();
                        // An entry index can be reused when a correction replaces history.
                        if entries
                            .get(start)
                            .and_then(public_response)
                            .is_some_and(|(_, v)| v == first_version)
                            && entries
                                .get(index)
                                .and_then(public_response)
                                .is_some_and(|(_, v)| v == version)
                            && let Some(range) = entries.get(start.min(index)..=start.max(index))
                        {
                            let text = range
                                .iter()
                                .filter_map(public_response)
                                .flat_map(|(chunks, _)| chunks)
                                .filter_map(|chunk| match chunk {
                                    AssistantMessageChunk::Message { block, .. } => {
                                        Some(block.to_markdown(cx))
                                    }
                                    _ => None,
                                })
                                .join("\n\n");
                            if quote {
                                this.quote_into_draft(&text, window, cx);
                            } else {
                                cx.write_to_clipboard(ClipboardItem::new_string(text));
                            }
                        }
                        this.response_selection = None;
                        cx.notify();
                    })
                    .log_err();
                },
            );
        }
        menu.entry(ui::t("Clear message selection"), None, move |_, cx| {
            view.update(cx, |this, cx| {
                this.response_selection = None;
                cx.notify();
            })
            .log_err();
        })
    }

    pub(super) fn quote_into_draft(
        &mut self,
        text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.message_editor.read(cx).is_composing(cx)
            || self.message_editor.read(cx).editor().read(cx).read_only(cx)
            || text.trim().is_empty()
        {
            return;
        }
        if let Err(error) = crate::message_editor::context::check_text(text) {
            self.handle_thread_error(error, cx);
            return;
        }
        let quote = quoted(text);
        if quote.len() > 64 * 1024 {
            self.handle_thread_error(anyhow!(ui::t("Attached text exceeds 64 KiB. Select a smaller excerpt or remove an attachment.")),cx);
            return;
        }
        self.message_editor.update(cx, |editor, cx| {
            let previous = editor.text(cx);
            editor.set_cursor_offset(previous.len(), window, cx);
            if !previous.is_empty() && !previous.ends_with('\n') {
                editor.insert_text("\n", window, cx);
            }
            editor.insert_text(&quote, window, cx);
            editor.focus_handle(cx).focus(window, cx);
        });
        cx.notify();
    }

    pub(super) fn transcript_actions(
        &self,
        index: usize,
        user: bool,
        cx: &Context<Self>,
    ) -> impl IntoElement + use<> {
        let can_fork = !user && !self.is_subagent() && {
            let thread = self.thread.read(cx);
            thread.entries().len() == index + 1
                && thread.status() == ThreadStatus::Idle
                && thread
                    .connection()
                    .supports_session_fork(thread.session_id())
        };
        let can_edit_draft = user
            && !self.is_subagent()
            && self
                .thread
                .read(cx)
                .entries()
                .get(index)
                .and_then(AgentThreadEntry::user_message)
                .is_some_and(|message| {
                    message
                        .meta
                        .as_ref()
                        .is_none_or(|meta| !meta.contains_key("luma.dev/replayed-input"))
                        && message
                            .content
                            .source_blocks()
                            .iter()
                            .any(|block| matches!(block, acp_v2::ContentBlock::Text(_)))
                });
        let quote = ui::t("Quote in draft");
        let snapshot = ui::t("View sent message");
        let branch = if user
            && self
                .thread
                .read(cx)
                .fork_cursor_before_entry(index)
                .is_some()
            && self
                .thread
                .read(cx)
                .connection()
                .supports_session_fork(&self.session_id)
        {
            ui::t("Edit in a fork")
        } else if can_fork {
            ui::t("Fork Thread")
        } else {
            ui::t("Edit in a new draft")
        };
        let mut row = h_flex().flex_none().gap_0p5();
        if user {
            row = row.child(
                IconButton::new(("sent-snapshot", index), IconName::FileTextOutlined)
                    .tab_index(0isize)
                    .icon_size(IconSize::Small)
                    .icon_color(Color::Muted)
                    .aria_label(snapshot)
                    .tooltip(Tooltip::text(snapshot))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        let Some(message) = this
                            .thread
                            .read(cx)
                            .entries()
                            .get(index)
                            .and_then(AgentThreadEntry::user_message)
                        else {
                            return;
                        };
                        let text = message.content.to_markdown(cx);
                        let workspace = this.workspace.clone();
                        window.defer(cx, move |window, cx| {
                            workspace
                                .update(cx, |workspace, cx| {
                                    crate::ui::open_read_only_markdown_buffer(
                                        workspace,
                                        snapshot.to_owned(),
                                        text,
                                        window,
                                        cx,
                                    )
                                })
                                .log_err();
                        });
                    })),
            );
        }
        row.when(!user || can_edit_draft, |row| {
            row.child(
                div()
                    .debug_selector(move || format!("quote-entry-{index}"))
                    .child(
                        IconButton::new(("quote-entry", index), IconName::ArrowDown)
                            .tab_index(0isize)
                            .icon_size(IconSize::Small)
                            .icon_color(Color::Muted)
                            .aria_label(quote)
                            .tooltip(Tooltip::text(quote))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                let entries = this.thread.read(cx).entries();
                                let text = if user {
                                    entries
                                        .get(index)
                                        .and_then(AgentThreadEntry::user_message)
                                        .and_then(visible_input)
                                } else {
                                    Self::get_agent_message_content(entries, index, cx)
                                };
                                if let Some(text) = text {
                                    this.quote_into_draft(&text, window, cx);
                                }
                            })),
                    ),
            )
        })
        .when(can_fork || can_edit_draft, |row| {
            row.child(
                IconButton::new(("branch-entry", index), IconName::GitBranch)
                    .tab_index(0isize)
                    .icon_size(IconSize::Small)
                    .icon_color(Color::Muted)
                    .aria_label(branch)
                    .tooltip(Tooltip::text(branch))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        let workspace = this.workspace.clone();
                        let id = this.root_thread_id;
                        let thread = this.thread.clone();
                        let draft = if user {
                            let Some(text) = thread
                                .read(cx)
                                .entries()
                                .get(index)
                                .and_then(AgentThreadEntry::user_message)
                                .and_then(visible_input)
                            else {
                                return;
                            };
                            if let Err(error) = crate::message_editor::context::check_text(&text) {
                                this.handle_thread_error(error, cx);
                                return;
                            }
                            Some(text)
                        } else {
                            None
                        };
                        window.defer(cx, move |window, cx| {
                            if let Some(panel) = workspace
                                .upgrade()
                                .and_then(|ws| ws.read(cx).panel::<AgentPanel>(cx))
                            {
                                panel.update(cx, |panel, cx| {
                                    panel.branch_from_entry(id, thread, index, draft, window, cx)
                                });
                            }
                        });
                    })),
            )
        })
    }

    pub(super) fn response_phases(
        &self,
        chunks: &[AssistantMessageChunk],
        cx: &App,
    ) -> Vec<Option<&'static str>> {
        let Some(tools) = agent_servers::SessionTools::for_thread(&self.thread, cx) else {
            return Vec::new();
        };
        // A single GPUI entry can contain several independent native messages,
        // with a diagram or a generated image preceding the final answer.
        tools.facts.with(|facts| {
            chunks
                .iter()
                .map(|chunk| {
                    let AssistantMessageChunk::Message { identity, .. } = chunk else {
                        return None;
                    };
                    let key = match identity {
                        MessageIdentity::Legacy(Some(id)) => id.0.as_ref(),
                        MessageIdentity::Keyed(id) => id.0.as_ref(),
                        _ => return None,
                    };
                    if facts.is_final_answer(key) {
                        Some(ui::t("Final response"))
                    } else if facts.message_kind(key) == Some(MessageKind::Commentary) {
                        Some(ui::t("Working note"))
                    } else {
                        None
                    }
                })
                .collect()
        })
    }

    pub(super) fn speaker(
        &self,
        index: usize,
        phase: Option<&'static str>,
        cx: &Context<Self>,
    ) -> Option<Div> {
        let thread = self.thread.read(cx);
        let first = thread
            .entries()
            .get(..index)?
            .iter()
            .rev()
            .take_while(|entry| !matches!(entry, AgentThreadEntry::UserMessage(_)))
            .all(|entry| !matches!(entry, AgentThreadEntry::AssistantMessage(_)));
        if !first && phase.is_none() {
            return None;
        }
        Some(
            h_flex()
                .debug_selector(move || format!("speaker-{index}"))
                .min_w_0()
                .gap_1p5()
                .mb_1p5()
                .when(first, |row| {
                    row.child(
                        self.agent_icon_from_external_svg
                            .clone()
                            .map(Icon::from_external_svg)
                            .unwrap_or_else(|| Icon::new(self.agent_icon))
                            .size(IconSize::Small)
                            .color(crate::ui::tool_status_color(Color::Muted, cx)),
                    )
                    .child(
                        Label::new(self.agent_display_name.clone())
                            .size(LabelSize::Small)
                            .weight(gpui::FontWeight::SEMIBOLD)
                            .truncate(),
                    )
                })
                .when_some(phase, |row, label| {
                    row.child(
                        Label::new(label)
                            .size(LabelSize::Small)
                            .color(crate::ui::tool_status_color(Color::Muted, cx)),
                    )
                }),
        )
    }

    pub(super) fn copy_plan(&self, cx: &mut App) {
        let Some(plan) = self.thread.read(cx).plan() else {
            return;
        };
        let text = match &plan.content {
            PlanContent::Markdown { markdown, .. } => markdown.read(cx).source().to_string(),
            PlanContent::Items(entries) => entries
                .iter()
                .map(|entry| {
                    let status = match entry.source.status {
                        acp_v2::PlanEntryStatus::Completed => "x",
                        acp_v2::PlanEntryStatus::InProgress => ">",
                        acp_v2::PlanEntryStatus::Cancelled => "-",
                        _ => " ",
                    };
                    format!("- [{status}] {}", entry.source.content)
                })
                .join("\n"),
        };
        if !text.is_empty() {
            cx.write_to_clipboard(ClipboardItem::new_string(text));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quote_preserves_markdown_and_line_boundaries() {
        assert_eq!(quoted("中文\r\n\r\n`x` 👩🏽‍💻"), "> 中文\n> \n> `x` 👩🏽‍💻\n\n");
    }
}
