use super::*;
use gpui::{EntityId, FollowMode};

const APPEAR: Duration = Duration::from_millis(128);
const DISCLOSE: Duration = Duration::from_millis(160);

#[derive(Default)]
pub(super) struct TranscriptMotion {
    reading: bool,
    unread: bool,
    tail_below_viewport: bool,
    dragging: bool,
    pub(super) hidden: bool,
    top: Option<ListOffset>,
    anchor: Rc<RefCell<Option<ReaderAnchor>>>,
    entering: HashMap<EntityId, Instant>,
    disclosure: Option<(acp_v2::ToolCallId, Instant)>,
    pub(super) hovered: Option<(EntityId, Instant)>,
    widths: RefCell<HashMap<EntityId, InputWidth>>,
}

struct InputWidth {
    source: acp_thread::MessageContentVersion,
    font: gpui::Font,
    size: Pixels,
    width: Option<Pixels>,
}

struct ReaderAnchor {
    entity: EntityId,
    byte: usize,
    above: Pixels,
    source: SharedString,
    corrected: Option<ListOffset>,
}

impl ThreadView {
    pub(in crate::conversation_view) fn pause_reading(&mut self, cx: &mut Context<Self>) {
        if !self.motion.reading {
            // Tail would silently re-arm when a selection or a collapse happens
            // to put the last line inside the viewport.
            self.list_state.set_follow_mode(FollowMode::Normal);
            self.motion.reading = true;
            self.motion.entering.clear();
            // The selection callback runs while Markdown is borrowed. Drain its
            // pending source only after returning to the dispatcher.
            let owner = cx.weak_entity();
            cx.defer(move |cx| {
                if let Some(view) = owner.upgrade() {
                    view.update(cx, |view, cx| view.sync_streaming_policy(cx));
                }
            });
            cx.notify();
        }
    }

    pub(super) fn follow_latest(&mut self, cx: &mut Context<Self>) {
        let was_reading = self.motion.reading;
        self.motion.reading = false;
        if was_reading {
            self.sync_streaming_policy(cx);
        }
        self.motion.unread = false;
        self.motion.tail_below_viewport = false;
        self.motion.top = None;
        self.motion.anchor.borrow_mut().take();
        self.list_state.set_follow_mode(FollowMode::Tail);
        cx.notify();
    }

    fn reached_end(&self) -> bool {
        let viewport = self.list_state.viewport_bounds();
        self.list_state
            .item_count()
            .checked_sub(1)
            .and_then(|index| self.list_state.bounds_for_item(index))
            .is_some_and(|last| last.bottom() <= viewport.bottom() + px(1.))
    }

    pub(super) fn user_scrolled(&mut self, cx: &mut Context<Self>) {
        self.motion.anchor.borrow_mut().take();
        if !self.list_state.is_following_tail()
            && self.reached_end()
            && !self.list_state.is_scrollbar_dragging()
        {
            self.follow_latest(cx);
        } else if !self.list_state.is_following_tail() && !self.reached_end() {
            self.pause_reading(cx);
        }
    }

    pub(super) fn prepare_transcript(&mut self, cx: &mut Context<Self>) {
        let now = cx.background_executor().now();
        if cx.reduce_motion() || self.thread.read(cx).status() != ThreadStatus::Generating {
            self.motion.entering.clear();
        } else {
            self.motion
                .entering
                .retain(|_, start| now.saturating_duration_since(*start) < APPEAR);
        }
        let dragging = self.list_state.is_scrollbar_dragging();
        if self.motion.dragging && !dragging {
            self.user_scrolled(cx);
        }
        self.motion.dragging = dragging;
        let top = (!self.list_state.is_following_tail()
            && !self.thread_search_visible
            && !dragging
            && self.editing_message.is_none())
        .then(|| self.list_state.logical_scroll_top());
        if self.motion.top != top || top.is_none() {
            let mut slot = self.motion.anchor.borrow_mut();
            if top.is_none()
                || !slot.as_mut().is_some_and(|line| {
                    line.corrected.take().is_some_and(|expected| {
                        top.is_some_and(|current| {
                            current.item_ix == expected.item_ix
                                && (current.offset_in_item - expected.offset_in_item).abs()
                                    <= px(1.)
                        })
                    })
                })
            {
                slot.take();
            }
        }
        self.motion.top = top;
        if self.list_state.is_following_tail() {
            self.motion.unread = false;
            self.motion.tail_below_viewport = false;
        }
    }

    pub(super) fn measure_paused_tail(&self, container: Div, cx: &Context<Self>) -> Div {
        if self.list_state.is_following_tail() {
            return container;
        }
        // An appended row is still unmeasured during render. Read its bounds
        // after the virtual list has laid out the new rows, without resuming
        // follow while the user inspects a tool or selects text.
        let owner = cx.weak_entity();
        container.on_children_prepainted(move |_, _, cx| {
            let Some(owner) = owner.upgrade() else {
                return;
            };
            let view = owner.read(cx);
            let below = !view.list_state.is_following_tail()
                && view.list_state.item_count() > 0
                && !view.reached_end();
            if view.motion.tail_below_viewport != below {
                cx.defer(move |cx| {
                    owner.update(cx, |view, cx| {
                        if !view.list_state.is_following_tail()
                            && view.motion.tail_below_viewport != below
                        {
                            view.motion.tail_below_viewport = below;
                            cx.notify();
                        }
                    });
                });
            }
        })
    }

    pub(in crate::conversation_view) fn note_output(
        &mut self,
        range: std::ops::Range<usize>,
        new: bool,
        cx: &mut Context<Self>,
    ) {
        if self.motion.hidden {
            return;
        }
        if !self.list_state.is_following_tail() {
            if !self.motion.unread {
                self.motion.unread = true;
                cx.notify();
            }
            return;
        }
        if !new || cx.reduce_motion() || self.thread.read(cx).status() != ThreadStatus::Generating {
            return;
        }
        let now = cx.background_executor().now();
        let entries = self.thread.read(cx).entries();
        // Backfilled history must never replay the entrance of older rows.
        for index in range.rev().take(8) {
            let Some(entry) = entries.get(index) else {
                continue;
            };
            if let Some(id) = appearance_id(entry) {
                self.motion.entering.insert(id, now);
            }
        }
    }

    pub(crate) fn set_transcript_hidden(&mut self, hidden: bool, cx: &mut Context<Self>) {
        if hidden == self.motion.hidden {
            return;
        }
        self.motion.hidden = hidden;
        if hidden {
            // A rapid switch back can make the editor look current again
            // before the panel's deferred selection events are processed.
            self.cancel_enhancement(cx);
            self.dismiss_prediction(false, cx);
        }
        self.motion.entering.clear();
        self.motion.disclosure = None;
        self.sync_streaming_policy(cx);
    }

    pub(super) fn sync_streaming_policy(&self, cx: &mut Context<Self>) {
        let paused = self.motion.hidden || self.thread_search_visible || self.motion.reading;
        self.thread
            .update(cx, |thread, cx| thread.set_streaming_paused(paused, cx));
    }

    pub(super) fn track_reading_line(
        &self,
        markdown: &Entity<Markdown>,
        mut body: MarkdownElement,
        cx: &Context<Self>,
    ) -> MarkdownElement {
        let view = cx.weak_entity();
        body = body.on_mermaid_zoom(move |_, cx| {
            view.update(cx, |this, cx| this.pause_reading(cx)).log_err();
        });
        let view = cx.weak_entity();
        body = body.on_selection_finished(move |selection, cx| {
            if selection.is_some() {
                view.update(cx, |this, cx| this.pause_reading(cx)).log_err();
            }
        });
        let Some(top) = self.motion.top else {
            #[cfg(feature = "test-support")]
            if let Some(observer) = self.observe_visible_reply.clone() {
                let markdown = markdown.clone();
                body = body.on_text_layout(move |layout, window, cx| {
                    if layout
                        .first_visible(window.content_mask().bounds.top())
                        .is_some()
                    {
                        observer(
                            markdown.entity_id(),
                            markdown
                                .read(cx)
                                .parsed_markdown_snapshot()
                                .source()
                                .clone(),
                        );
                    }
                });
            }
            return body;
        };
        let slot = self.motion.anchor.clone();
        let entity = markdown.entity_id();
        let source = markdown
            .read(cx)
            .parsed_markdown_snapshot()
            .source()
            .clone();
        // A list item may span many screens. Keep the source line, not just
        // the outer row, stable across wrapping and async child measurements.
        body.on_text_layout(move |text, window, _| {
            let bounds = window.content_mask().bounds;
            let mut slot = slot.borrow_mut();
            if let Some(anchor) = slot.as_mut() {
                if anchor.entity != entity {
                    return;
                }
                if source.get(..anchor.byte) != anchor.source.get(..anchor.byte) {
                    slot.take();
                } else if let Some(y) = text.source_top(anchor.byte) {
                    let delta = y - bounds.top() - anchor.above;
                    if delta.abs() > px(0.75) {
                        // GPUI consumes this request in the same prepaint pass.
                        // ListState is already borrowed at this point.
                        let mut target = bounds;
                        target.origin.y += delta;
                        anchor.corrected = Some(ListOffset {
                            item_ix: top.item_ix,
                            offset_in_item: top.offset_in_item + delta,
                        });
                        window.request_autoscroll(target);
                    }
                    return;
                } else {
                    slot.take();
                }
            }
            if let Some((byte, y)) = text.first_visible(bounds.top() + px(2.)) {
                *slot = Some(ReaderAnchor {
                    entity,
                    byte,
                    above: y - bounds.top(),
                    source: source.clone(),
                    corrected: None,
                });
            }
        })
    }

    pub(super) fn latest_button(&self, cx: &Context<Self>) -> Option<Div> {
        if self.list_state.is_following_tail()
            || self.motion.dragging
            || !self.motion.tail_below_viewport
        {
            return None;
        }
        let label = if self.motion.unread {
            ui::t("New output · Back to latest")
        } else {
            ui::t("Back to latest")
        };
        Some(
            h_flex()
                .w_full()
                .h_8()
                .flex_none()
                .justify_end()
                .pr_3()
                .child(
                    div()
                        .debug_selector(|| "agent-jump-to-latest".into())
                        .child(
                            Button::new("back-to-latest", label)
                                .aria_label(label)
                                .tab_index(0isize)
                                .label_size(LabelSize::Small)
                                .style(ButtonStyle::Outlined)
                                .start_icon(
                                    Icon::new(IconName::ArrowDown)
                                        .size(IconSize::Small)
                                        .color(Color::Accent),
                                )
                                .on_click(cx.listener(|this, _, _, cx| this.follow_latest(cx))),
                        ),
                ),
        )
    }

    pub(super) fn begin_disclosure(&mut self, id: &acp_v2::ToolCallId, cx: &App) {
        self.motion.disclosure =
            (!cx.reduce_motion()).then(|| (id.clone(), cx.background_executor().now()));
    }

    pub(super) fn prompt_width(
        &self,
        editor: EntityId,
        source: acp_thread::MessageContentVersion,
        text: &str,
        window: &Window,
        cx: &App,
    ) -> Option<Pixels> {
        let settings = theme_settings::ThemeSettings::get_global(cx);
        let font = settings.agent_message_font();
        let size = settings.agent_buffer_font_size(cx);
        let mut widths = self.motion.widths.borrow_mut();
        if let Some(measured) = widths.get(&editor)
            && measured.source == source
            && measured.font == font
            && measured.size == size
        {
            return measured.width;
        }
        let width = MessageEditor::transcript_text_width(text, window, cx);
        // Only dimensions are cached. Keep at most a few screens of prompts
        // and never hold the editor or its source alive after a rewind.
        if widths.len() >= 64 {
            widths.clear();
        }
        widths.insert(
            editor,
            InputWidth {
                source,
                font,
                size,
                width,
            },
        );
        width
    }

    pub(super) fn hover_opacity(&self, owner: EntityId, window: &Window, cx: &App) -> f32 {
        if !cx.reduce_motion()
            && let Some((id, start)) = self.motion.hovered
            && id == owner
        {
            let elapsed = cx
                .background_executor()
                .now()
                .saturating_duration_since(start);
            let progress = elapsed.as_secs_f32() / 0.1;
            if progress < 1. {
                window.request_animation_frame();
                return 0.6 + 0.4 * progress;
            }
        }
        1.
    }

    pub(super) fn animated_row(
        &self,
        entry: &AgentThreadEntry,
        row: AnyElement,
        cx: &App,
    ) -> AnyElement {
        if cx.reduce_motion() || self.motion.hidden {
            return row;
        }
        let now = cx.background_executor().now();
        let transition = match (entry, &self.motion.disclosure) {
            (AgentThreadEntry::ToolCall(tool), Some((id, start))) if tool.id == *id => {
                Some((*start, DISCLOSE, tool.label.entity_id()))
            }
            _ => appearance_id(entry).and_then(|id| {
                self.motion
                    .entering
                    .get(&id)
                    .map(|start| (*start, APPEAR, id))
            }),
        };
        let Some((start, duration, identity)) = transition else {
            return row;
        };
        let elapsed = now.saturating_duration_since(start);
        if elapsed >= duration {
            return row;
        }
        let remaining = 1. - elapsed.as_secs_f32() / duration.as_secs_f32();
        div()
            .w_full()
            .child(row)
            .with_animation(
                ("transcript-appear", identity),
                Animation::new(duration).with_max_fps(30.),
                move |container, _| container.opacity(1. - 0.24 * remaining * remaining),
            )
            .into_any_element()
    }
}

fn appearance_id(entry: &AgentThreadEntry) -> Option<EntityId> {
    match entry {
        AgentThreadEntry::AssistantMessage(message) => message.chunks.first().and_then(|chunk| {
            let AssistantMessageChunk::Message { block, .. } = chunk else {
                return None;
            };
            Some(block.markdowns().next()?.entity_id())
        }),
        AgentThreadEntry::ToolCall(call) if call.status() == ToolCallStatus::InProgress => {
            Some(call.label.entity_id())
        }
        _ => None,
    }
}
