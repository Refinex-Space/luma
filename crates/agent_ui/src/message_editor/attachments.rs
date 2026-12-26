use super::*;
use gpui::ScrollHandle;
use std::cell::Cell;
use ui::Tooltip;

#[derive(Default)]
pub(super) struct AttachmentStrip {
    scroll: ScrollHandle,
    newest: Cell<Option<CreaseId>>,
    pub(super) expanded: bool,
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
        if editor.read_only(cx)
            || self
                .mention_set
                .read(cx)
                .mention_uri_for_crease(&id)
                .is_none()
        {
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

impl MessageEditor {
    pub(super) fn attachment_details(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let store = self.mention_set.read(cx);
        if self.in_transcript || store.is_empty() {
            return None;
        }
        let editor = self.editor.read(cx);
        let creases = editor.display_map.read(cx).crease_snapshot();
        let expanded = self.attachments.expanded;
        let capabilities = self.session_capabilities.read();
        let mut bytes = 0usize;
        let mut count = 0usize;
        let mut rows = v_flex()
            .id("attachment-details")
            .w_full()
            .min_w_0()
            .max_h(px(148.))
            .overflow_y_scroll()
            .overflow_x_hidden()
            .gap_2()
            .px_1();
        let mut warning = None;
        for (id, _) in creases.creases() {
            let Some((uri, result, version)) = store.preview(id) else {
                continue;
            };
            count += 1;
            let mut preview = None;
            let (size, state) = match result {
                Some(Ok(Mention::Image(image))) => {
                    if !capabilities.supports_images() {
                        warning = Some(crate::mention_set::unsupported_image_message());
                    }
                    let padding = image
                        .data
                        .as_bytes()
                        .iter()
                        .rev()
                        .take_while(|b| **b == b'=')
                        .count();
                    (
                        (image.data.len() / 4 * 3).saturating_sub(padding),
                        ui::t("Image"),
                    )
                }
                Some(Ok(mention @ Mention::Text { content, .. }))
                    if capabilities.supports_embedded_context() =>
                {
                    if expanded && self.can_store_mention(uri, mention, cx) {
                        preview = Some(content.clone());
                    }
                    (
                        content.len(),
                        version.map_or(ui::t("Snapshot"), |value| value.as_ref()),
                    )
                }
                Some(Ok(Mention::Text { .. } | Mention::Link)) => {
                    if !matches!(
                        uri,
                        MentionUri::File { .. }
                            | MentionUri::Directory { .. }
                            | MentionUri::Fetch { .. }
                    ) {
                        warning = Some(ui::t("This model cannot receive the attached content. Switch models or remove the attachment.").to_owned());
                    }
                    let path = uri.to_uri();
                    if expanded {
                        preview = Some(path.to_string());
                    }
                    (path.as_str().len(), ui::t("Path only"))
                }
                Some(Err(_)) => {
                    warning = Some(context::unavailable().to_string());
                    (0, ui::t("Unavailable"))
                }
                None => (0, ui::t("Loading…")),
            };
            bytes = bytes.saturating_add(size);
            if expanded {
                let name = uri.name();
                rows = rows.child(
                    v_flex()
                        .w_full()
                        .min_w_0()
                        .gap_1()
                        .child(
                            h_flex()
                                .gap_1()
                                .w_full()
                                .min_w_0()
                                .child(div().min_w_0().flex_1().overflow_hidden().child(
                                    Label::new(name).size(LabelSize::Small).truncate_middle(),
                                ))
                                .child(
                                    Label::new(format!("{state} · {size} B"))
                                        .color(Color::Muted)
                                        .size(LabelSize::Small),
                                )
                                .when(!editor.read_only(cx), |row| {
                                    row.child(
                                        IconButton::new(("remove-context", count), IconName::Close)
                                            .icon_size(IconSize::Small)
                                            .aria_label(ui::t("Remove attachment"))
                                            .tooltip(Tooltip::text(ui::t("Remove attachment")))
                                            .on_click(cx.listener(move |this, _, window, cx| {
                                                this.remove_attachment(id, window, cx)
                                            })),
                                    )
                                }),
                        )
                        .when_some(preview, |column, text| {
                            column.child(
                                div()
                                    .w_full()
                                    .min_w_0()
                                    .text_ui_sm(cx)
                                    .font_buffer(cx)
                                    .child(text),
                            )
                        }),
                );
            }
        }
        if count == 0 {
            return None;
        }
        let title = if expanded {
            ui::t("Collapse context preview")
        } else {
            ui::t("Preview attachments")
        };
        let target = agent_servers::NativeProvider::from_id(&self.agent_id)
            .map(|provider| {
                provider
                    .label()
                    .split('·')
                    .next()
                    .unwrap_or_default()
                    .trim()
            })
            .unwrap_or(&self.agent_id.0);
        let label = warning.clone().unwrap_or_else(|| {
            format!("{target} · {} × {count} · {bytes} B", ui::t("Attachments"))
        });
        Some(
            v_flex()
                .flex_none()
                .w_full()
                .min_w_0()
                .pr_3()
                .child(
                    h_flex()
                        .min_w_0()
                        .w_full()
                        .child(
                            IconButton::new(
                                "attachment-details-toggle",
                                if expanded {
                                    IconName::ChevronUp
                                } else {
                                    IconName::ChevronDown
                                },
                            )
                            .icon_size(IconSize::Small)
                            .aria_label(title)
                            .tooltip(Tooltip::text(title))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.attachments.expanded = !this.attachments.expanded;
                                cx.notify();
                            })),
                        )
                        .child(
                            div()
                                .id("attachment-details-label")
                                .min_w_0()
                                .flex_1()
                                .cursor_pointer()
                                .tooltip(Tooltip::text(label.clone()))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.attachments.expanded = !this.attachments.expanded;
                                    cx.notify();
                                }))
                                .child(Label::new(label).size(LabelSize::Small).truncate().color(
                                    if warning.is_some() {
                                        Color::Warning
                                    } else {
                                        Color::Muted
                                    },
                                )),
                        ),
                )
                .when(expanded, |column| column.child(rows))
                .into_any_element(),
        )
    }

    pub(super) fn editor_context_strip(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        use ui::Toggleable as _;
        if self.in_transcript || !self.context.enabled {
            return None;
        }
        let (snapshot, label, detail, color) = match self.outgoing_snapshot(cx) {
            Ok(Some(snapshot)) => {
                let label = snapshot.label();
                let detail = snapshot.details();
                (Some(snapshot), label, detail, Color::Default)
            }
            Ok(None) => {
                let label = ui::t("Already attached").to_string();
                (None, label.clone(), label, Color::Muted)
            }
            Err(error) => {
                let label = error.to_string();
                (None, label.clone(), label, Color::Warning)
            }
        };
        let pinned = self.context.pinned;
        let expanded = self.context.expanded;
        let path_only = self.context.path_only;
        let editing = !self.editor.read(cx).read_only(cx);
        let preview = if expanded {
            ui::t("Collapse context preview")
        } else {
            ui::t("Preview editor context")
        };
        let pin = if pinned {
            ui::t("Follow active editor")
        } else {
            ui::t("Pin this snapshot")
        };
        let path = if path_only {
            ui::t("Include editor text")
        } else {
            ui::t("Send relative path only")
        };
        let row = h_flex()
            .id("editor-context-strip")
            .debug_selector(|| "editor-context-strip".into())
            .min_w_0()
            .w_full()
            .gap_1()
            .child(
                IconButton::new(
                    "editor-context-preview",
                    if expanded {
                        IconName::ChevronUp
                    } else {
                        IconName::ChevronDown
                    },
                )
                .icon_size(IconSize::Small)
                .aria_label(preview)
                .tooltip(Tooltip::text(preview))
                .on_click(cx.listener(|this, _, _, cx| {
                    this.context.expanded = !this.context.expanded;
                    cx.notify();
                })),
            )
            .child(
                div()
                    .id("editor-context-label")
                    .min_w_0()
                    .flex_1()
                    .overflow_hidden()
                    .cursor_pointer()
                    .tooltip(Tooltip::text(format!("{label}\n{detail}")))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.context.expanded = !this.context.expanded;
                        cx.notify();
                    }))
                    .child(
                        Label::new(label)
                            .color(color)
                            .size(LabelSize::Small)
                            .truncate_middle(),
                    ),
            )
            .when(editing, |row| {
                row.when(self.context.snapshot.is_some(), |row| {
                    row.child(
                        IconButton::new("editor-context-path", IconName::Link)
                            .icon_size(IconSize::Small)
                            .aria_label(path)
                            .tooltip(Tooltip::text(path))
                            .toggle_state(path_only)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.context.path_only = !this.context.path_only;
                                this.context.generation += 1;
                                cx.notify();
                            })),
                    )
                })
                .when(self.context.snapshot.is_some() || pinned, |row| {
                    row.child(
                        IconButton::new(
                            "editor-context-pin",
                            if pinned {
                                IconName::Unpin
                            } else {
                                IconName::Pin
                            },
                        )
                        .icon_size(IconSize::Small)
                        .aria_label(pin)
                        .tooltip(Tooltip::text(pin))
                        .toggle_state(pinned)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.context.pinned = !this.context.pinned;
                            this.context.generation += 1;
                            this.track_editor(cx);
                            cx.notify();
                        })),
                    )
                })
                .child(
                    IconButton::new("editor-context-remove", IconName::Close)
                        .icon_size(IconSize::Small)
                        .aria_label(ui::t("Remove editor context"))
                        .tooltip(Tooltip::text(ui::t("Remove editor context")))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.toggle_editor_context(cx);
                            window.focus(&this.focus_handle(cx), cx);
                        })),
                )
            });
        Some(
            v_flex()
                .min_w_0()
                .w_full()
                .flex_none()
                .pr_3()
                .child(row)
                .when(expanded, |column| {
                    column.child(
                        v_flex()
                            .id("editor-context-content")
                            .w_full()
                            .min_w_0()
                            .max_h(px(130.))
                            .overflow_y_scroll()
                            .overflow_x_hidden()
                            .gap_1()
                            .px_2()
                            .py_1()
                            .bg(cx.theme().colors().element_background)
                            .rounded_md()
                            .child(
                                Label::new(detail)
                                    .size(LabelSize::Small)
                                    .color(Color::Muted),
                            )
                            .when_some(snapshot, |column, snapshot| {
                                column.child(
                                    div()
                                        .min_w_0()
                                        .w_full()
                                        .text_ui_sm(cx)
                                        .font_buffer(cx)
                                        .child(snapshot.preview().to_string()),
                                )
                            }),
                    )
                })
                .into_any_element(),
        )
    }
}
