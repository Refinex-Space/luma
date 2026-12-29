use super::*;
use editor::display_map::is_invisible;
use gpui::{DismissEvent, EventEmitter, FocusHandle, Focusable, Role, ScrollHandle};
use smol::channel::Sender;
use ui::{KeyBinding, Modal, ModalFooter, ModalHeader, TintColor, WithScrollbar, prelude::*};
use workspace::{DismissDecision, ModalView, MultiWorkspace, MultiWorkspaceEvent};

pub(super) type Completion = Sender<Result<ProjectTransaction>>;

struct Change {
    location: SharedString,
    before: SharedString,
    after: SharedString,
}

fn visible_text(sign: char, text: &str) -> SharedString {
    let mut visible = String::new();
    for line in text.split_inclusive('\n') {
        if !visible.is_empty() {
            visible.push('\n');
        }
        visible.push(sign);
        visible.push(' ');
        let trailing = line.trim_end_matches([' ', '\t', '\n']).len();
        for (index, character) in line.char_indices() {
            match character {
                '\t' => visible.push('⇥'),
                '\n' => visible.push('⏎'),
                ' ' if index >= trailing => visible.push('·'),
                character if is_invisible(character) => visible.extend(character.escape_unicode()),
                character => visible.push(character),
            }
        }
    }
    visible.into()
}

fn changes(snapshot: &text::BufferSnapshot, edits: &[(Range<usize>, String)]) -> Vec<Change> {
    // Context is bounded so a one-character fix in a long line cannot turn
    // into a second copy of the entire source in the modal.
    let context = |range: &Range<usize>| {
        let start = snapshot.offset_to_point(range.start);
        let end = snapshot.offset_to_point(range.end);
        let before = start.column.min(128) as usize;
        let after = (snapshot.line_len(end.row).saturating_sub(end.column)).min(128) as usize;
        snapshot.clip_offset(range.start.saturating_sub(before), Bias::Right)
            ..snapshot.clip_offset(range.end.saturating_add(after), Bias::Left)
    };
    edits
        .chunk_by(|left, right| context(&left.0).end >= context(&right.0).start)
        .filter_map(|group| {
            let first = &group.first()?.0;
            let last = &group.last()?.0;
            let start = snapshot.offset_to_point_utf16(first.start);
            let end = snapshot.offset_to_point_utf16(last.end);
            let region = context(first).start..context(last).end;
            let original: String = snapshot.text_for_range(region.clone()).collect();
            let mut proposed = String::new();
            let mut cursor = region.start;
            for (range, replacement) in group {
                proposed.extend(snapshot.text_for_range(cursor..range.start));
                proposed.push_str(replacement);
                cursor = range.end;
            }
            proposed.extend(snapshot.text_for_range(cursor..region.end));
            Some(Change {
                location: format!(
                    "{}:{}–{}:{}",
                    start.row + 1,
                    start.column + 1,
                    end.row + 1,
                    end.column + 1
                )
                .into(),
                before: visible_text('-', &original),
                after: visible_text('+', &proposed),
            })
        })
        .collect()
}

pub(super) fn show(
    plan: FixPlan,
    completion: Option<Completion>,
    window: &mut Window,
    cx: &mut Context<QualityService>,
) {
    let service = cx.weak_entity();
    // Editor actions and dock buttons may dispatch while the workspace is still borrowed.
    window.defer(cx, move |window, cx| {
        let Some(service) = service.upgrade() else {
            return;
        };
        let Some(multi) = window.root::<MultiWorkspace>().flatten() else {
            return;
        };
        let workspace = multi.read(cx).workspace().clone();
        if workspace.entity_id() != service.read(cx).workspace.entity_id()
            || completion.as_ref().is_some_and(Sender::is_closed)
        {
            return;
        }
        workspace.update(cx, |workspace, cx| {
            if workspace.has_active_modal(window, cx) {
                return;
            }
            workspace.toggle_modal(window, cx, |_, cx: &mut Context<FixPreview>| {
                cx.subscribe(&multi, |preview, _, event, cx| {
                    if matches!(event, MultiWorkspaceEvent::ActiveWorkspaceChanged { .. }) {
                        preview.cancel(cx);
                    }
                })
                .detach();
                let mut preview = FixPreview {
                    focus: cx.focus_handle(),
                    cancel_focus: cx.focus_handle(),
                    confirm_focus: cx.focus_handle(),
                    scroll: ScrollHandle::new(),
                    service: service.downgrade(),
                    completion,
                    content: None,
                    error: None,
                };
                match plan.check(service.read(cx), cx) {
                    Ok(()) => {
                        let target = service.read(cx).display_path(&plan.path, cx);
                        let changes = changes(plan.buffer.read(cx).as_text_snapshot(), &plan.edits);
                        cx.observe(&service, |preview, _, cx| preview.refresh(cx))
                            .detach();
                        cx.observe(&plan.buffer, |preview, _, cx| preview.refresh(cx))
                            .detach();
                        preview.content = Some(Content {
                            plan,
                            target,
                            changes,
                        });
                    }
                    Err(error) => preview.fail(error, cx),
                }
                preview
            });
        });
    });
}

#[test]
fn preview_shows_the_combined_result_of_related_edits() {
    let original = "print('😀') # comment";
    let buffer = text::Buffer::new(
        text::ReplicaId::LOCAL,
        text::BufferId::new(1).expect("id"),
        original,
    );
    let start = original.find(" #").expect("comment");
    let changes = changes(
        buffer.snapshot(),
        &[
            (0..0, "# comment\n".into()),
            (start..original.len(), String::new()),
        ],
    );
    let [change] = changes.as_slice() else {
        panic!("one hunk")
    };
    assert_eq!(change.before.as_ref(), "- print('😀') # comment");
    assert_eq!(change.after.as_ref(), "+ # comment⏎\n+ print('😀')");
    assert_eq!(
        visible_text('+', "\t \u{202e}  \n").as_ref(),
        "+ ⇥ \\u{202e}··⏎"
    );
}

struct Content {
    plan: FixPlan,
    target: String,
    changes: Vec<Change>,
}

pub(super) struct FixPreview {
    focus: FocusHandle,
    cancel_focus: FocusHandle,
    confirm_focus: FocusHandle,
    scroll: ScrollHandle,
    service: WeakEntity<QualityService>,
    completion: Option<Completion>,
    content: Option<Content>,
    error: Option<String>,
}

impl FixPreview {
    fn move_focus(&self, backwards: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.content.is_some()
            && (self.cancel_focus.is_focused(window)
                || (backwards && self.focus.is_focused(window)))
        {
            window.focus(&self.confirm_focus, cx);
        } else {
            window.focus(&self.cancel_focus, cx);
        }
    }

    fn cancel(&mut self, cx: &mut Context<Self>) {
        self.content = None;
        self.completion = None;
        cx.emit(DismissEvent);
    }

    fn refresh(&mut self, cx: &mut Context<Self>) {
        let Some(content) = &self.content else {
            return;
        };
        let result = self
            .service
            .upgrade()
            .context(ui::t("Workspace closed"))
            .and_then(|service| content.plan.check(service.read(cx), cx));
        if let Err(error) = result {
            self.fail(error, cx);
        }
    }

    fn finish(&mut self, result: Result<ProjectTransaction>) {
        if let Some(completion) = self.completion.take()
            && let Err(error) = completion.try_send(result)
            && !error.is_closed()
        {
            log::error!("Duplicate code quality fix completion");
        }
    }

    fn fail(&mut self, error: anyhow::Error, cx: &mut Context<Self>) {
        self.content = None;
        let message = error.to_string();
        self.error = Some(message.clone());
        self.finish(Err(error.context(editor::PresentedCodeActionError(message))));
        cx.notify();
    }

    fn confirm(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(content) = self.content.take() else {
            return;
        };
        let Some(service) = self.service.upgrade() else {
            self.fail(anyhow::anyhow!(ui::t("Workspace closed")), cx);
            return;
        };
        if !Workspace::for_window(window, cx).is_some_and(|workspace| {
            workspace.entity_id() == service.read(cx).workspace.entity_id()
                && workspace.read(cx).active_modal::<Self>(cx).as_ref() == Some(&cx.entity())
        }) || self.completion.as_ref().is_some_and(Sender::is_closed)
        {
            self.cancel(cx);
            return;
        }

        let result = service.update(cx, |service, cx| {
            let plan = content.plan;
            let path = plan.path.clone();
            let buffer = plan.buffer.clone();
            let request = service.request_id;
            let in_scope = service
                .run
                .as_ref()
                .is_some_and(|run| run.includes(&path, plan.stamp));
            let transaction = service.apply_checked(plan, cx)?;
            let version = buffer.read(cx).version();
            // Edited events invalidate the old report and can schedule a debounce
            // for each split. Recheck once, after those subscriptions have run.
            cx.defer_in(window, move |service, _, cx| {
                if service.request_id == request
                    && buffer.read(cx).as_text_snapshot().version() == &version
                    && buffer_path(buffer.read(cx), cx).as_ref() == Some(&path)
                {
                    service.recheck_applied_fix(path, in_scope, cx);
                }
            });
            anyhow::Ok(transaction)
        });
        match result {
            Ok(transaction) => {
                self.finish(Ok(transaction));
                cx.emit(DismissEvent);
            }
            Err(error) => self.fail(error, cx),
        }
    }
}

impl Focusable for FixPreview {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl EventEmitter<DismissEvent> for FixPreview {}

impl ModalView for FixPreview {
    fn on_before_dismiss(&mut self, _: &mut Window, _: &mut Context<Self>) -> DismissDecision {
        self.content = None;
        self.completion = None;
        DismissDecision::Dismiss(true)
    }
}

impl Render for FixPreview {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let title = ui::t("Review Quick Fix");
        let mut body = v_flex()
            .id("quality-fix-changes")
            .flex_1()
            .min_h_0()
            .px_3()
            .pb_3()
            .gap_2()
            .overflow_y_scroll()
            .track_scroll(&self.scroll);
        let mut buttons = h_flex().gap_2().child(
            Button::new("quality-fix-cancel", ui::t("Cancel"))
                .track_focus(&self.cancel_focus)
                .tab_index(0_isize)
                .key_binding(KeyBinding::for_action_in(&menu::Cancel, &self.focus, cx))
                .on_click(cx.listener(|this, _, _, cx| this.cancel(cx))),
        );
        if let Some(content) = &self.content {
            let plan = &content.plan;
            body = body
                .child(
                    v_flex()
                        .flex_none()
                        .child(Label::new(format!("{} · {}", plan.rule, plan.fix.message)))
                        .child(Label::new(content.target.clone()).color(Color::Muted)),
                )
                .children(content.changes.iter().map(|change| {
                    v_flex()
                        .flex_none()
                        .child(
                            Label::new(change.location.clone())
                                .size(LabelSize::Small)
                                .color(Color::Muted),
                        )
                        .child(
                            v_flex()
                                .w_full()
                                .px_2()
                                .py_1()
                                .rounded_sm()
                                .bg(cx.theme().colors().editor_background)
                                .when(!change.before.is_empty(), |block| {
                                    block.child(
                                        Label::new(change.before.clone())
                                            .buffer_font(cx)
                                            .color(Color::Deleted),
                                    )
                                })
                                .when(!change.after.is_empty(), |block| {
                                    block.child(
                                        Label::new(change.after.clone())
                                            .buffer_font(cx)
                                            .color(Color::Created),
                                    )
                                }),
                        )
                }));
            buttons = buttons.child(
                Button::new("quality-fix-confirm", ui::t("Apply Quick Fix"))
                    .track_focus(&self.confirm_focus)
                    .style(ButtonStyle::Tinted(TintColor::Accent))
                    .tab_index(0_isize)
                    .key_binding(KeyBinding::for_action_in(&menu::Confirm, &self.focus, cx))
                    .on_click(cx.listener(|this, _, window, cx| this.confirm(window, cx))),
            );
        } else if let Some(error) = &self.error {
            body = body.child(Label::new(error.clone()).color(Color::Error));
        }
        let height = self.content.as_ref().map_or(164., |content| {
            let lines = content
                .changes
                .iter()
                .map(|change| 2 + change.before.lines().count() + change.after.lines().count())
                .sum::<usize>();
            (166. + lines as f32 * 20.).min(520.)
        });
        let dialog = v_flex()
            .id("quality-fix-preview")
            .role(Role::Dialog)
            .aria_label(title)
            .key_context("QualityFixPreview")
            .track_focus(&self.focus)
            .w(px(620.).min(window.viewport_size().width * 0.94))
            .h(px(height).min(window.viewport_size().height * 0.72))
            .elevation_3(cx)
            .overflow_hidden()
            .on_action(cx.listener(|this, _: &menu::Cancel, _, cx| this.cancel(cx)))
            .on_action(cx.listener(|this, _: &menu::SelectNext, window, cx| {
                this.move_focus(false, window, cx)
            }))
            .on_action(cx.listener(|this, _: &menu::SelectPrevious, window, cx| {
                this.move_focus(true, window, cx)
            }))
            .on_action(cx.listener(|this, _: &menu::Confirm, window, cx| {
                if this.cancel_focus.is_focused(window) {
                    this.cancel(cx);
                } else {
                    this.confirm(window, cx);
                }
            }))
            .child(
                Modal::new("quality-fix-modal", None)
                    .header(
                        ModalHeader::new()
                            .icon(Icon::new(IconName::DiffUnified).color(Color::Muted))
                            .headline(title)
                            .show_dismiss_button(true),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_1()
                            .min_h_0()
                            .vertical_scrollbar_for(&self.scroll, window, cx)
                            .child(body),
                    )
                    .footer(ModalFooter::new().end_slot(buttons)),
            );
        crate::measure_in_tests("quality-fix-preview", dialog)
    }
}
