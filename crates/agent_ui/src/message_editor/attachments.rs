use super::*;
use gpui::ScrollHandle;
use std::cell::Cell;
use ui::Tooltip;

#[derive(Default)]
pub(super) struct AttachmentStrip {
    scroll: ScrollHandle,
    newest: Cell<Option<CreaseId>>,
}

impl MessageEditor {
    pub(crate) fn attachment_strip(
        &self,
        owner: WeakEntity<Self>,
        editing: bool,
        cx: &App,
    ) -> Option<AnyElement> {
        let store = self.mention_set.read(cx);
        if store.is_empty() {
            return None;
        }
        let editor = self.editor.read(cx);
        let creases = editor.display_map.read(cx).crease_snapshot();
        let attachments = creases
            .creases()
            .filter_map(|(id, _)| Some((id, store.attachment(id, cx)?.clone())))
            .collect::<Vec<_>>();
        let (index, (newest, _)) = attachments
            .iter()
            .enumerate()
            .max_by_key(|(_, (id, _))| *id)?;
        let removable = editing && !editor.read_only(cx);
        let sent = self.in_transcript && !editing;
        if !sent && self.attachments.newest.get() < Some(*newest) {
            self.attachments.newest.set(Some(*newest));
            self.attachments.scroll.scroll_to_item(index);
        }
        let height = if sent { px(60.) } else { px(72.) };
        let strip = h_flex()
            .id(("attachments", editor.buffer().entity_id()))
            .debug_selector(move || {
                if sent {
                    "sent-attachments".into()
                } else {
                    "draft-attachments".into()
                }
            })
            .min_w_0()
            .w_full()
            .flex_none()
            .gap_2()
            .py_1()
            .overflow_x_scroll()
            .track_scroll(&self.attachments.scroll)
            .on_scroll({
                let scroll = self.attachments.scroll.clone();
                move |_, _, cx| {
                    if scroll.max_offset().x > px(0.) {
                        cx.stop_propagation();
                    }
                }
            })
            .when(sent, |row| row.child(div().flex_1().min_w_0()))
            .children(
                attachments
                    .into_iter()
                    .enumerate()
                    .map(|(index, (id, preview))| {
                        let image = preview.read(cx).is_image;
                        let group: SharedString =
                            format!("attachment-{}", preview.entity_id()).into();
                        div()
                            .id(("attachment", preview.entity_id()))
                            .debug_selector(move || format!("attachment-{index}"))
                            .relative()
                            .group(group.clone())
                            .flex_none()
                            .h(height)
                            .w(if image { height } else { px(158.) })
                            .child(preview)
                            .when(removable, |card| {
                                let owner = owner.clone();
                                card.child(
                                    div()
                                        .absolute()
                                        .right_1()
                                        .top_1()
                                        .debug_selector(move || {
                                            format!("remove-attachment-{index}")
                                        })
                                        .rounded_full()
                                        .bg(cx.theme().colors().elevated_surface_background)
                                        .border_1()
                                        .border_color(cx.theme().colors().border_variant)
                                        .opacity(0.)
                                        .group_hover(group, |style| style.opacity(1.))
                                        .child(
                                            IconButton::new("remove", IconName::Close)
                                                .icon_size(IconSize::Small)
                                                .aria_label(ui::t("Remove attachment"))
                                                .tooltip(Tooltip::text(ui::t("Remove attachment")))
                                                .on_click(move |_, window, cx| {
                                                    cx.stop_propagation();
                                                    owner
                                                        .update(cx, |this, cx| {
                                                            this.remove_attachment(id, window, cx)
                                                        })
                                                        .log_err();
                                                }),
                                        ),
                                )
                            })
                    }),
            );
        let scroll = self.attachments.scroll.clone();
        let colors = cx.theme().colors();
        let background = if self.in_transcript {
            colors.panel_background
        } else {
            colors.editor_background
        };
        let edges = gpui::canvas(
            |_, _, _| (),
            move |bounds, _, window, _| {
                let offset = -scroll.offset().x;
                let width = px(12.).min(bounds.size.width * 0.5);
                for (remaining, x, angle) in [
                    (offset, bounds.left(), 270.),
                    (scroll.max_offset().x - offset, bounds.right() - width, 90.),
                ] {
                    if remaining > px(1.) {
                        let edge = gpui::Bounds::new(
                            gpui::point(x, bounds.top()),
                            gpui::size(width, bounds.size.height),
                        );
                        window.paint_quad(gpui::fill(
                            edge,
                            gpui::linear_gradient(
                                angle,
                                gpui::linear_color_stop(background.opacity(0.), 0.),
                                gpui::linear_color_stop(background, 1.),
                            ),
                        ));
                    }
                }
            },
        )
        .absolute()
        .inset_0();
        Some(
            div()
                .relative()
                .flex_none()
                .min_w_0()
                .w_full()
                .child(strip)
                .child(edges)
                .into_any_element(),
        )
    }

    pub(crate) fn transcript_body(&self, cx: &App) -> String {
        let editor = self.editor.read(cx);
        let snapshot = editor.buffer().read(cx).snapshot(cx);
        let creases = editor.display_map.read(cx).crease_snapshot();
        let store = self.mention_set.read(cx);
        let mut start = MultiBufferOffset(0);
        let mut text = String::new();
        for (id, crease) in creases.creases() {
            if store.attachment(id, cx).is_none() {
                continue;
            }
            let range = crease.range().to_offset(&snapshot);
            text.extend(snapshot.text_for_range(start..range.start));
            start = range.end;
            if snapshot.chars_at(start).next() == Some(' ') {
                start = start + 1usize;
            }
        }
        text.extend(snapshot.text_for_range(start..snapshot.len()));
        text
    }

    fn remove_attachment(&mut self, id: CreaseId, window: &mut Window, cx: &mut Context<Self>) {
        let editor = self.editor.read(cx);
        if editor.read_only(cx) || self.mention_set.read(cx).attachment(id, cx).is_none() {
            return;
        }
        let snapshot = editor.buffer().read(cx).snapshot(cx);
        let creases = editor.display_map.read(cx).crease_snapshot();
        let Some((_, crease)) = creases.creases().find(|(key, _)| *key == id) else {
            return;
        };
        let anchors = crease.range();
        if !anchors.start.is_valid(&snapshot) || !anchors.end.is_valid(&snapshot) {
            return;
        }
        let mut range = anchors.to_offset(&snapshot);
        if snapshot.chars_at(range.end).next() == Some(' ') {
            range.end = range.end + 1usize;
        }
        self.mention_set
            .update(cx, |store, cx| store.remove_mention(&id, cx));
        self.editor.update(cx, |editor, cx| {
            editor.finalize_last_transaction(cx);
            editor.transact(window, cx, |editor, _, cx| {
                editor.remove_creases([id], cx);
                editor.edit([(range, "")], cx);
            });
            editor.finalize_last_transaction(cx);
        });
        window.focus(&self.focus_handle(cx), cx);
        cx.notify();
    }
}
