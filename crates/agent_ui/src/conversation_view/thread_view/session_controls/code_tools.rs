use super::*;
use agent_servers::code;
use anyhow::{Context as _, ensure};
use text::ToOffset as _;

impl ThreadView {
    fn share_code_selection(&mut self, edits: bool, cx: &mut Context<Self>) -> Result<()> {
        let project = self.thread.read(cx).project().clone();
        let workspace = self
            .workspace
            .upgrade()
            .context(ui::t("Workspace unavailable"))?;
        let workspace = workspace.read(cx);
        ensure!(
            workspace.project() == &project,
            ui::t("Project access restricted")
        );
        let editor = workspace
            .active_item_as::<Editor>(cx)
            .context(ui::t("Select code in an open editor first."))?;
        let (buffer, range) = {
            let editor = editor.read(cx);
            let multi = editor.buffer().read(cx);
            let buffer = multi
                .as_singleton()
                .context(ui::t("Select code in an open editor first."))?;
            let snapshot = multi.snapshot(cx);
            let [selection] = editor.selections.disjoint_anchors() else {
                anyhow::bail!(ui::t("Choose one selection to share."))
            };
            let (start, _) = snapshot
                .anchor_to_buffer_anchor(selection.start)
                .context(ui::t("Selection unavailable"))?;
            let (end, _) = snapshot
                .anchor_to_buffer_anchor(selection.end)
                .context(ui::t("Selection unavailable"))?;
            let contents = buffer.read(cx).snapshot();
            let range = start.to_offset(&contents)..end.to_offset(&contents);
            ensure!(
                !range.is_empty() && range.len() <= 8192,
                ui::t("Select between 1 byte and 8 KiB of code.")
            );
            crate::message_editor::context::check_excerpt(&contents, range.clone())?;
            (buffer, range)
        };
        code::share(&self.thread, &buffer, range, edits, cx)
    }

    fn reveal_code(
        &mut self,
        location: &code::Location,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<()> {
        let workspace = self
            .workspace
            .upgrade()
            .context(ui::t("Workspace unavailable"))?;
        let project = self.thread.read(cx).project().clone();
        ensure!(
            workspace.read(cx).project() == &project && code::shared(&self.thread, cx),
            ui::t("Project access restricted")
        );
        let buffer = location.resolve(&project, cx)?;
        let start = buffer.read(cx).offset_to_point(location.range.start);
        let end = buffer.read(cx).offset_to_point(location.range.end);
        self.details = None;
        let editor = workspace.update(cx, |workspace, cx| {
            workspace.open_project_item::<Editor>(None, buffer, true, true, true, true, window, cx)
        });
        editor.update(cx, |editor, cx| {
            editor.change_selections(
                SelectionEffects::scroll(Autoscroll::center()).unfold(),
                window,
                cx,
                |selections| selections.select_ranges([start..end]),
            );
        });
        cx.notify();
        Ok(())
    }

    pub(super) fn render_code_tools(&self, cx: &Context<Self>) -> Div {
        let idle = self.thread.read(cx).status() == ThreadStatus::Idle;
        let mut column = v_flex()
            .gap_1()
            .w_full()
            .min_w_0()
            .px_1p5()
            .child(Self::section_heading(ui::t("Editor tools"), cx));
        let Some(report) = code::report(&self.thread, cx) else {
            let instruction =
                ui::t("Share one selection with this session. Review each request before it runs.");
            return column.child(Label::new(instruction).size(LabelSize::Small).color(Color::Muted)).child(
                h_flex().gap_1().flex_wrap().children(
                    [
                        ("share-code-selection", ui::t("Share read-only"), false),
                        ("share-code-edits", ui::t("Review edits"), true),
                    ]
                    .into_iter()
                    .map(|(id, label, edits)| {
                        let hint = if edits {
                            ui::t("Allow requests for text edits. Each change needs a separate approval.")
                        } else {
                            ui::t("Allow requests to read this selection and related symbols.")
                        };
                        div().debug_selector(move || id.into()).child(
                            Button::new(id, label)
                                .label_size(LabelSize::Small)
                                .tab_index(0isize)
                                .disabled(!idle)
                                .style(ButtonStyle::Filled)
                                .tooltip(Tooltip::text(hint))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if let Err(error) = this.share_code_selection(edits, cx) {
                                        this.handle_thread_error(error, cx);
                                    }
                                    cx.notify();
                                })),
                        )
                    }),
                ),
            );
        };
        let tasks = report.tasks;
        let can_run = code::supports_tasks(&self.thread, cx);
        let hint = if can_run {
            ui::t("Builds and tests run project code. Each request needs separate approval.")
        } else {
            ui::t("Task execution requires a verified unrestricted runtime.")
        };
        column = column
            .child(Label::new(report.target).size(LabelSize::Small).truncate())
            .child(
                Label::new(if report.edits {
                    ui::t("Review each change")
                } else {
                    ui::t("Read-only")
                })
                .size(LabelSize::Small)
                .color(Color::Muted),
            )
            .child(
                h_flex()
                    .gap_1()
                    .flex_wrap()
                    .when(report.edits, |row| {
                        row.child(
                            Button::new(
                                "allow-code-tasks",
                                if tasks {
                                    ui::t("Block task requests")
                                } else {
                                    ui::t("Allow task requests")
                                },
                            )
                            .label_size(LabelSize::Small)
                            .tab_index(0isize)
                            .disabled(!idle || report.running || (!tasks && !can_run))
                            .tooltip(Tooltip::text(hint))
                            .on_click(cx.listener(
                                move |this, _, _, cx| {
                                    if let Err(error) = code::allow_tasks(&this.thread, !tasks, cx)
                                    {
                                        this.handle_thread_error(error, cx);
                                    }
                                },
                            )),
                        )
                    })
                    .child(
                        Button::new("unshare-code", ui::t("Stop sharing"))
                            .label_size(LabelSize::Small)
                            .tab_index(0isize)
                            .on_click(
                                cx.listener(|this, _, _, cx| code::unshare(&this.thread, cx)),
                            ),
                    ),
            );
        if report.conflict {
            column = column.child(
                Label::new(ui::t(
                    "The document changed. Compare the preview and share the new selection.",
                ))
                .color(Color::Warning)
                .size(LabelSize::Small),
            );
        }
        for (index, location) in report.locations.into_iter().enumerate() {
            let id = format!("code-location-{index}");
            let name = location.path.path.as_unix_str();
            let filename = name.rsplit('/').next().unwrap_or(name);
            let label = match name.split_once('/') {
                Some((module, _)) => format!(
                    "{module} · {filename}:{}:{}",
                    location.line, location.column
                ),
                None => format!("{filename}:{}:{}", location.line, location.column),
            };
            let title = format!("{name}:{}:{}", location.line, location.column);
            column = column.child(
                div()
                    .debug_selector({
                        let id = id.clone();
                        move || id
                    })
                    .child(
                        Button::new(SharedString::from(id), label)
                            .label_size(LabelSize::Small)
                            .tab_index(0isize)
                            .tooltip(Tooltip::text(title))
                            .start_icon(Icon::new(IconName::File).size(IconSize::Small))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                if let Err(error) = this.reveal_code(&location, window, cx) {
                                    this.handle_thread_error(error, cx);
                                }
                            })),
                    ),
            );
        }
        if !report.summary.is_empty() || report.conflict {
            let shown = if report.conflict {
                report.preview
            } else {
                report.summary
            };
            let link = shown.clone();
            column = column
                .child(
                    div()
                        .when(report.failed, |area| {
                            area.text_color(cx.theme().status().error)
                        })
                        .id("code-result")
                        .w_full()
                        .max_h(px(138.))
                        .overflow_y_scroll()
                        .font_buffer(cx)
                        .text_ui_sm(cx)
                        .child(shown),
                )
                .child(
                    h_flex()
                        .flex_wrap()
                        .child(
                            Button::new("code-attach", ui::t("Add result to draft"))
                                .disabled(!idle || report.conflict)
                                .label_size(LabelSize::Small)
                                .tab_index(0isize)
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    if !code::report(&this.thread, cx).is_some_and(|report| {
                                        report.summary == link && !report.conflict
                                    }) {
                                        return;
                                    }
                                    this.attach_code_evidence(None, window, cx);
                                    this.details = None;
                                    cx.notify();
                                })),
                        )
                        .child(
                            Button::new("code-git-review", ui::t("Open Git diff"))
                                .label_size(LabelSize::Small)
                                .tab_index(0isize)
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.open_integration("git::DiffHead", window, cx);
                                })),
                        ),
                );
        }
        for (index, hunk) in report.hunks.iter().enumerate() {
            let label = hunk
                .lines()
                .nth(1)
                .unwrap_or("Diff")
                .chars()
                .take(32)
                .collect::<String>();
            let side = if hunk.starts_with("unstaged") {
                ui::t("Unstaged")
            } else {
                ui::t("Staged")
            };
            column = column.child(
                Button::new(("code-hunk", index), format!("{side} · {label}"))
                    .tab_index(0isize)
                    .label_size(LabelSize::Small)
                    .tooltip(Tooltip::text(ui::t("Add result to draft")))
                    .disabled(!idle || report.conflict)
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.attach_code_evidence(Some(index), window, cx)
                    })),
            );
        }
        if report.undo_available {
            column = column.child(
                Button::new("code-undo", ui::t("Undo IDE edit"))
                    .disabled(!idle || report.running || report.conflict)
                    .tab_index(0isize)
                    .label_size(LabelSize::Small)
                    .on_click(cx.listener(|this, _, window, cx| {
                        let Ok(preview) = code::undo_preview(&this.thread, cx) else {
                            this.handle_thread_error(
                                anyhow!(ui::t("Selection changed. Share it again.")),
                                cx,
                            );
                            return;
                        };
                        let confirm = window.prompt(
                            gpui::PromptLevel::Warning,
                            ui::t("Undo this editor change?"),
                            Some(&preview),
                            &[
                                gpui::PromptButton::cancel(ui::t("Cancel")),
                                gpui::PromptButton::new(ui::t("Undo")),
                            ],
                            cx,
                        );
                        cx.spawn(async move |this, cx| {
                            if !matches!(confirm.await, Ok(1)) {
                                return;
                            }
                            let result = this.update(cx, |this, cx| {
                                code::undo_editor_change(&this.thread, &preview, cx)
                            });
                            let result = match result {
                                Ok(Ok(task)) => task.await,
                                _ => Err(anyhow!(ui::t("Selection changed. Share it again."))),
                            };
                            if let Err(error) = result {
                                this.update(cx, |this, cx| this.handle_thread_error(error, cx))
                                    .log_err();
                            }
                        })
                        .detach();
                    })),
            );
        }
        if !report.activity.is_empty() {
            column = column
                .child(Self::section_heading(ui::t("Recent IDE requests"), cx))
                .children(report.activity.into_iter().map(|line| {
                    Label::new(line)
                        .size(LabelSize::Small)
                        .color(Color::Muted)
                        .truncate()
                }));
        }
        column
    }

    fn attach_code_evidence(
        &mut self,
        index: Option<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Ok(text) = code::evidence(&self.thread, index, cx) else {
            self.handle_thread_error(anyhow!(ui::t("Selection changed. Share it again.")), cx);
            return;
        };
        self.message_editor.update(cx, |editor, cx| {
            editor.insert_text(&format!("\n\n{text}\n"), window, cx)
        });
        self.details = None;
        cx.notify();
    }
}

impl ThreadView {
    pub(super) fn render_resource_grants(&self, cx: &Context<Self>) -> Div {
        let state = agent_servers::resources::status(&self.thread, cx);
        let mut column = v_flex()
            .w_full()
            .min_w_0()
            .px_1p5()
            .gap_1()
            .child(Self::section_heading(ui::t("Shared resources"), cx));
        if state.entries.is_empty() {
            column = column.child(
                Label::new(ui::t("Nothing shared with this session."))
                    .size(LabelSize::Small)
                    .color(Color::Muted),
            );
        }
        for (reference, group, label, access, minutes) in state.entries {
            let full = format!("{} · {}", group.title(), label);
            let scope = format!("{access} · {minutes} {}", ui::t("min left"));
            column =
                column.child(
                    v_flex()
                        .w_full()
                        .min_w_0()
                        .gap_0p5()
                        .child(
                            h_flex()
                                .w_full()
                                .min_w_0()
                                .justify_between()
                                .gap_1()
                                .child(div().flex_1().min_w_0().child(
                                    Label::new(full.clone()).truncate().size(LabelSize::Small),
                                ))
                                .child(
                                    Button::new(
                                        SharedString::from(format!("revoke-resource-{reference}")),
                                        ui::t("Stop sharing"),
                                    )
                                    .label_size(LabelSize::Small)
                                    .tab_index(0isize)
                                    .tooltip(Tooltip::text(full))
                                    .on_click(cx.listener(
                                        move |this, _, _, cx| {
                                            agent_servers::resources::revoke(
                                                &this.thread,
                                                reference,
                                                cx,
                                            );
                                            cx.notify();
                                        },
                                    )),
                                ),
                        )
                        .child(Label::new(scope).size(LabelSize::Small).color(Color::Muted)),
                );
        }
        column = column.child(
            h_flex().gap_1().flex_wrap().children(
                [
                    ("database::ToggleFocus", ui::t("Database")),
                    ("servers::ToggleFocus", "SSH"),
                    ("browser::OpenBrowser", ui::t("New browser tab")),
                ]
                .into_iter()
                .map(|(action, title)| {
                    Button::new(action, title)
                        .disabled(cx.build_action(action, None).is_err())
                        .label_size(LabelSize::Small)
                        .style(ButtonStyle::Filled)
                        .tab_index(0isize)
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.open_integration(action, window, cx)
                        }))
                }),
            ),
        );
        if state.running {
            column = column.child(
                Label::new(ui::t("Resource request in progress"))
                    .size(LabelSize::Small)
                    .color(Color::Muted),
            );
        }
        column.children(state.recent.into_iter().map(|activity| {
            let text = activity.text.clone();
            h_flex()
                .w_full()
                .min_w_0()
                .gap_1()
                .child(
                    div().flex_1().min_w_0().child(
                        Label::new(text.clone())
                            .size(LabelSize::Small)
                            .color(Color::Muted)
                            .truncate(),
                    ),
                )
                .when(activity.can_reveal(), |row| {
                    row.child(
                        Button::new(
                            SharedString::from(format!("show-resource-{}", activity.id)),
                            ui::t("View result"),
                        )
                        .tab_index(0isize)
                        .label_size(LabelSize::Small)
                        .tooltip(Tooltip::text(text))
                        .on_click(cx.listener(
                            move |this, _, window, cx| {
                                if activity.reveal(&this.thread, window, cx).is_err() {
                                    this.handle_thread_error(
                                        anyhow!(ui::t("The result is no longer available.")),
                                        cx,
                                    );
                                }
                            },
                        )),
                    )
                })
        }))
    }
}
