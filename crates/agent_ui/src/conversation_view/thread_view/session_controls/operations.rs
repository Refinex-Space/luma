use super::*;
use agent_servers::session_operations::{Access, Entry, Outcome, Request};

#[derive(Default)]
pub(super) struct Operations {
    open: bool,
    identity_epoch: Option<u64>,
    pending: Option<Task<()>>,
    result: Option<Outcome>,
    error: Option<String>,
    editor: Option<Entity<Editor>>,
}

#[derive(Clone)]
enum Operation {
    Request(Request),
    Resume(Entry),
    Review,
}

impl Operation {
    fn confirmation(&self) -> Option<(&'static str, String, &'static str)> {
        match self {
            Self::Review => Some((
                ui::t("Review uncommitted changes?"),
                ui::t("Codex will start a read-only review in this session. Model usage may be billed.").to_owned(),
                ui::t("Review"),
            )),
            Self::Request(Request::ToggleArchive(entry)) => Some((
                if entry.archived { ui::t("Restore archived thread?") } else { ui::t("Archive this thread?") },
                if entry.current {
                    ui::t("Archiving closes the current Codex session.").to_owned()
                } else {
                    format!("{}\n{}", entry.title(), entry.id())
                },
                if entry.archived { ui::t("Restore") } else { ui::t("Archive Thread") },
            )),
            Self::Request(Request::RevertLast(_)) => Some((
                ui::t("Remove the last turn from Codex history?"),
                ui::t("The last turn will be permanently removed from this conversation. Files on disk stay unchanged. Reopen the session to continue.").to_owned(),
                ui::t("Remove last turn"),
            )),
            Self::Request(Request::SavePausedGoal { objective, .. }) => Some((
                ui::t("Save this goal in paused mode?"),
                objective.to_owned(),
                ui::t("Save"),
            )),
            Self::Request(Request::ClearGoal(goal)) => Some((
                ui::t("Clear this session goal?"),
                goal.objective.clone(),
                ui::t("Clear"),
            )),
            _ => None,
        }
    }
}

impl ThreadView {
    fn operations_ready(&self, cx: &Context<Self>) -> bool {
        self.details.as_ref().is_some_and(|details| {
            details.section == SessionSection::Overview
                && details.operations.open
                && details.operations.pending.is_none()
        }) && !self.is_submitting_draft()
            && !self.has_queued_messages()
            && self.owns_composer(cx)
    }

    fn run_operation(&mut self, operation: Operation, window: &mut Window, cx: &mut Context<Self>) {
        let Some(access) = Access::for_thread(&self.thread, cx) else {
            return;
        };
        if !self.operations_ready(cx) || !access.idle {
            return;
        }
        if self.details.as_ref().is_some_and(|details| {
            details
                .operations
                .identity_epoch
                .is_some_and(|epoch| epoch != access.identity_epoch)
        }) {
            if let Some(details) = &mut self.details {
                details.operations = Operations {
                    open: true,
                    identity_epoch: Some(access.identity_epoch),
                    error: Some(
                        ui::t("The session changed. Open session details again.").to_owned(),
                    ),
                    ..Default::default()
                };
                cx.notify();
            }
            return;
        }
        let confirmation = operation.confirmation().map(|(title, detail, confirm)| {
            window.prompt(
                gpui::PromptLevel::Warning,
                title,
                Some(&detail),
                &[
                    gpui::PromptButton::cancel(ui::t("Cancel")),
                    gpui::PromptButton::new(confirm),
                ],
                cx,
            )
        });
        let identity_epoch = access.identity_epoch;
        let pending = cx.spawn_in(window, async move |this, cx| {
            let approved = match confirmation {
                Some(answer) => matches!(answer.await, Ok(1)),
                None => true,
            };
            this.update_in(cx, |this, window, cx| {
                let Some(details) = &mut this.details else {
                    return;
                };
                details.operations.pending = None;
                cx.notify();
                if !approved || !this.operations_ready(cx) {
                    return;
                }
                if let Err(error) = this.perform_operation(access, operation, window, cx)
                    && let Some(details) = &mut this.details
                {
                    details.operations.error = Some(error.to_string());
                }
            })
            .log_err();
        });
        if let Some(details) = &mut self.details {
            details.operations.identity_epoch = Some(identity_epoch);
            details.operations.pending = Some(pending);
            details.operations.error = None;
            cx.notify();
        }
    }

    fn perform_operation(
        &mut self,
        access: Access,
        operation: Operation,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<()> {
        let request = match operation {
            Operation::Review => {
                access.validate(cx)?;
                anyhow::ensure!(
                    !self.show_external_source_prompt_warning,
                    ui::t("Review Before Sending")
                );
                anyhow::ensure!(
                    access.read_only,
                    ui::t("Choose read-only permissions to start a review.")
                );
                // Use the native submission path so the review has the same
                // turn, interrupt and approval lifecycle as a typed command.
                cx.emit(AcpThreadViewEvent::Interacted);
                self.send_content(
                    Task::ready(Ok(Some((vec!["/review".into()], Vec::new())))),
                    true,
                    window,
                    cx,
                );
                self.details = None;
                return Ok(());
            }
            Operation::Resume(entry) => {
                access.validate(cx)?;
                return self.resume_history_entry(entry, window, cx);
            }
            Operation::Request(request) => request,
        };
        let response = access.request(request, cx)?;
        let pending = cx.spawn_in(window, async move |this, cx| {
            let result = response.await;
            this.update_in(cx, |this, window, cx| {
                if let Ok(result) = &result {
                    this.sync_history_entry(result, cx);
                }
                let Some(details) = &mut this.details else {
                    return;
                };
                let state = &mut details.operations;
                state.pending = None;
                match result {
                    Err(error) => {
                        state.error = Some(error.to_string());
                        state.result = None;
                        state.editor = None;
                    }
                    Ok(result) => {
                        state.error = None;
                        state.editor = None;
                        state.result = Some(result);
                        if let Some(editor) = match &state.result {
                            Some(Outcome::Preview { entry, .. })
                                if entry.idle && !entry.archived =>
                            {
                                Some((
                                    ui::t("Rename Thread"),
                                    entry.name.as_deref().unwrap_or_default(),
                                ))
                            }
                            Some(Outcome::Goal(_)) => Some((ui::t("Session goal"), "")),
                            _ => None,
                        } {
                            state.editor = Some(cx.new(|cx| {
                                let mut input = Editor::single_line(window, cx);
                                input.set_placeholder_text(editor.0, window, cx);
                                input.set_text(editor.1.to_owned(), window, cx);
                                input
                            }));
                        }
                    }
                }
                cx.notify();
            })
            .log_err();
        });
        if let Some(details) = &mut self.details {
            details.operations.pending = Some(pending);
            cx.notify();
        }
        Ok(())
    }

    fn resume_history_entry(
        &self,
        entry: Entry,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<()> {
        anyhow::ensure!(
            !entry.current && !entry.archived && entry.idle,
            "Session is unavailable"
        );
        let panel = self
            .workspace
            .upgrade()
            .and_then(|workspace| workspace.read(cx).panel::<AgentPanel>(cx))
            .context("Agent panel is unavailable")?;
        let session = entry.session_id()?;
        let dirs = self
            .thread
            .read(cx)
            .work_dirs()
            .cloned()
            .context("Missing project folder")?;
        let agent = self
            .server_view
            .upgrade()
            .context("Session closed")?
            .read(cx)
            .agent_key()
            .clone();
        let existing = ThreadMetadataStore::try_global(cx).and_then(|store| {
            store
                .read(cx)
                .entry_by_agent_session(&self.agent_id, &session)
                .cloned()
        });
        if let Some(metadata) = &existing {
            anyhow::ensure!(
                metadata.agent_id == self.agent_id
                    && metadata.remote_connection.is_none()
                    && metadata.folder_paths() == &dirs,
                ui::t("This thread belongs to another runtime.")
            );
        }
        let title = entry.name.map(SharedString::from);
        // Switching the panel may read the outgoing ThreadView to preserve
        // its draft, so finish updating this view first.
        window.defer(cx, move |window, cx| {
            panel.update(cx, |panel, cx| {
                if let Some(metadata) = existing {
                    panel.load_agent_thread(
                        agent,
                        metadata.thread_id,
                        Some(dirs),
                        title,
                        true,
                        AgentThreadSource::AgentPanel,
                        window,
                        cx,
                    );
                } else {
                    panel.external_thread_by_session(
                        agent,
                        session,
                        Some(dirs),
                        title,
                        true,
                        AgentThreadSource::AgentPanel,
                        window,
                        cx,
                    );
                }
            });
        });
        Ok(())
    }

    fn sync_history_entry(&self, result: &Outcome, cx: &mut Context<Self>) {
        let (entry, rename) = match result {
            Outcome::Renamed(entry) => (entry, true),
            Outcome::ArchiveChanged(entry) => (entry, false),
            _ => return,
        };
        let Some(store) = ThreadMetadataStore::try_global(cx) else {
            return;
        };
        let Some(session) = entry.session_id().log_err() else {
            return;
        };
        let Some(mut metadata) = store
            .read(cx)
            .entry_by_agent_session(&self.agent_id, &session)
            .cloned()
        else {
            return;
        };
        if metadata.agent_id != self.agent_id
            || metadata.remote_connection.is_some()
            || self.thread.read(cx).work_dirs() != Some(metadata.folder_paths())
        {
            return;
        }
        store.update(cx, |store, cx| {
            if rename {
                metadata.title = entry.name.clone().map(SharedString::from);
                store.save(metadata, cx);
            } else if entry.archived {
                store.archive(metadata.thread_id, None, cx);
            } else {
                store.unarchive(metadata.thread_id, cx);
            }
        });
    }

    pub(super) fn session_operations(&self, state: &Operations, cx: &Context<Self>) -> Option<Div> {
        // These outcomes retire the driver. The receipt must stay visible
        // even when its command channel has already closed.
        if let Some(result @ (Outcome::Reverted | Outcome::Unconfirmed)) = &state.result {
            return Some(self.operation_result(result, state, cx));
        }
        if let Some(Outcome::ArchiveChanged(entry)) = &state.result
            && entry.current
        {
            return Some(operation_text(
                ui::t("Thread archived."),
                Color::Success,
                cx,
            ));
        }
        let access = Access::for_thread(&self.thread, cx)?;
        let mut area = v_flex().flex_none().min_w_0().gap_1().child(
            Self::detail_action(
                "session-operations",
                IconName::Settings,
                ui::t("Session actions"),
                "",
                if state.open {
                    IconName::ChevronDown
                } else {
                    IconName::ChevronRight
                },
            )
            .aria_expanded(state.open)
            .on_click(cx.listener(|this, _, _, cx| {
                if let Some(details) = &mut this.details {
                    details.operations.open = !details.operations.open;
                    cx.notify();
                }
            })),
        );
        if !state.open {
            return Some(area);
        }
        if state.pending.is_some() {
            return Some(area.child(operation_text(ui::t("Loading…"), Color::Muted, cx)));
        }
        if !access.idle || self.is_submitting_draft() || self.has_queued_messages() {
            return Some(area.child(operation_text(
                ui::t("Wait for the session and queue to finish."),
                Color::Muted,
                cx,
            )));
        }
        let controls = h_flex()
            .w_full()
            .flex_wrap()
            .gap_1()
            .when(access.history, |row| {
                row.child(operation_button(
                    "session-history",
                    ui::t("History"),
                    Request::History {
                        archived: false,
                        cursor: None,
                    },
                    cx,
                ))
                .child(operation_button(
                    "session-archived",
                    ui::t("Archived threads"),
                    Request::History {
                        archived: true,
                        cursor: None,
                    },
                    cx,
                ))
            })
            .child(operation_button(
                "session-goal",
                ui::t("Session goal"),
                Request::Goal,
                cx,
            ))
            .child(operation_button(
                "session-mcp",
                ui::t("MCP Servers"),
                Request::Servers(None),
                cx,
            ))
            .child(operation_button(
                "session-plugins",
                ui::t("Plugins"),
                Request::Plugins,
                cx,
            ))
            .child(
                Button::new("session-review", ui::t("Review with Codex"))
                    .label_size(LabelSize::Small)
                    .tab_index(0isize)
                    .disabled(!access.read_only || self.show_external_source_prompt_warning)
                    .tooltip(Tooltip::text(if self.show_external_source_prompt_warning {
                        ui::t("Review Before Sending")
                    } else if access.read_only {
                        ui::t("Review uncommitted changes?")
                    } else {
                        ui::t("Choose read-only permissions to start a review.")
                    }))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.run_operation(Operation::Review, window, cx)
                    })),
            );
        area = area.child(controls);
        if !access.history {
            area = area.child(operation_text(
                ui::t("Codex cannot verify ownership of API key history."),
                Color::Muted,
                cx,
            ));
        }
        if state.identity_epoch != Some(access.identity_epoch) {
            return Some(area);
        }
        if let Some(error) = &state.error {
            area = area.child(operation_text(error.clone(), Color::Error, cx));
        }
        if let Some(result) = &state.result {
            area = area.child(self.operation_result(result, state, cx));
        }
        Some(area)
    }

    fn operation_result(&self, result: &Outcome, state: &Operations, cx: &Context<Self>) -> Div {
        let mut content = v_flex().min_w_0().gap_1().px_1p5().py_1().flex_none();
        match result {
            Outcome::History {
                archived,
                entries,
                next,
            } => {
                content = content.child(Self::section_heading(
                    if *archived {
                        ui::t("Archived threads")
                    } else {
                        ui::t("History")
                    },
                    cx,
                ));
                if entries.is_empty() {
                    content = content.child(operation_text(ui::t("None"), Color::Muted, cx));
                }
                for entry in entries {
                    let action = Operation::Request(Request::Preview(entry.clone()));
                    content = content.child(
                        Self::detail_action(
                            SharedString::from(format!("session-preview-{}", entry.id())),
                            IconName::Thread,
                            entry.title().to_owned(),
                            if entry.current {
                                ui::t("Current Thread")
                            } else {
                                ui::t("Preview")
                            },
                            IconName::ChevronRight,
                        )
                        .on_click(cx.listener(
                            move |this, _, window, cx| {
                                this.run_operation(action.clone(), window, cx)
                            },
                        )),
                    );
                }
                if let Some(next) = next {
                    content = content.child(operation_button(
                        "session-history-next",
                        ui::t("Next Page"),
                        Request::History {
                            archived: *archived,
                            cursor: Some(next.clone()),
                        },
                        cx,
                    ));
                }
            }
            Outcome::Preview {
                entry,
                messages,
                rollback,
            } => {
                content = content
                    .child(Self::section_heading(ui::t("Preview"), cx))
                    .child(operation_text(entry.title().to_owned(), Color::Default, cx))
                    .child(operation_text(entry.id().to_owned(), Color::Muted, cx));
                if entry.name.is_some() && !entry.preview.is_empty() {
                    content =
                        content.child(operation_text(entry.preview.clone(), Color::Muted, cx));
                }
                for (user, text) in messages {
                    content = content.child(operation_text(
                        format!(
                            "{} · {text}",
                            if *user {
                                ui::t("You")
                            } else {
                                self.agent_display_name.as_ref()
                            }
                        ),
                        Color::Default,
                        cx,
                    ));
                }
                if !entry.idle {
                    return content.child(operation_text(ui::t("Unavailable"), Color::Muted, cx));
                }
                let mut actions = h_flex().w_full().flex_wrap().gap_1();
                if !entry.archived && !entry.current {
                    let entry = entry.clone();
                    actions = actions.child(
                        Button::new("session-resume", ui::t("Resume"))
                            .label_size(LabelSize::Small)
                            .tab_index(0isize)
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.run_operation(Operation::Resume(entry.clone()), window, cx)
                            })),
                    );
                }
                actions = actions.child(operation_button(
                    "session-archive",
                    if entry.archived {
                        ui::t("Restore")
                    } else {
                        ui::t("Archive Thread")
                    },
                    Request::ToggleArchive(entry.clone()),
                    cx,
                ));
                if let Some(rollback) = rollback {
                    actions = actions.child(
                        operation_button(
                            "session-revert",
                            ui::t("Remove last turn"),
                            Request::RevertLast(rollback.clone()),
                            cx,
                        )
                        .color(Color::Warning),
                    );
                }
                content = content.child(actions);
                if let Some(editor) = &state.editor {
                    let entry = entry.clone();
                    content = content.child(operation_input(
                        editor,
                        ui::t("Rename"),
                        move |name| Request::Rename {
                            entry: entry.clone(),
                            name,
                        },
                        cx,
                    ));
                }
            }
            Outcome::Goal(goal) => {
                content = content.child(Self::section_heading(ui::t("Session goal"), cx));
                if let Some(goal) = goal {
                    let usage = match goal.token_budget {
                        Some(budget) => format!("{} / {budget}", goal.tokens_used),
                        None => goal.tokens_used.to_string(),
                    };
                    content = content
                        .child(operation_text(goal.objective.clone(), Color::Default, cx))
                        .child(operation_text(
                            format!("{} · {} {usage}", goal.status_label(), ui::t("Token usage")),
                            Color::Muted,
                            cx,
                        ))
                        .child(operation_button(
                            "session-clear-goal",
                            ui::t("Clear"),
                            Request::ClearGoal(goal.clone()),
                            cx,
                        ));
                } else {
                    content = content.child(operation_text(ui::t("None"), Color::Muted, cx));
                }
                if let Some(editor) = &state.editor {
                    let previous = goal.clone();
                    content = content.child(operation_input(
                        editor,
                        ui::t("Save paused"),
                        move |objective| Request::SavePausedGoal {
                            previous: previous.clone(),
                            objective,
                        },
                        cx,
                    ));
                }
            }
            Outcome::Servers { servers, next } => {
                content = content.child(Self::section_heading(ui::t("MCP Servers"), cx));
                if servers.is_empty() {
                    content = content.child(operation_text(ui::t("None"), Color::Muted, cx));
                }
                for server in servers {
                    let status = match server.auth {
                        Some(auth) => format!("{} · {auth}", server.status),
                        None => server.status.to_owned(),
                    };
                    content = content.child(operation_text(
                        format!("{} · {status}", server.name),
                        Color::Default,
                        cx,
                    ));
                    if server.discovery_failed {
                        content = content.child(operation_text(
                            ui::t("Could not load tools."),
                            Color::Warning,
                            cx,
                        ));
                    } else if !server.tools.is_empty() {
                        content = content.child(operation_text(
                            server.tools.join(" · "),
                            Color::Muted,
                            cx,
                        ));
                    }
                }
                if let Some(next) = next {
                    content = content.child(operation_button(
                        "session-mcp-next",
                        ui::t("Next Page"),
                        Request::Servers(Some(next.clone())),
                        cx,
                    ));
                }
            }
            Outcome::Plugins {
                plugins,
                incomplete,
            } => {
                content = content.child(Self::section_heading(ui::t("Plugins"), cx));
                if *incomplete {
                    content = content.child(operation_text(
                        ui::t("Some plugin catalogs are unavailable."),
                        Color::Warning,
                        cx,
                    ));
                } else if plugins.is_empty() {
                    content = content.child(operation_text(ui::t("None"), Color::Muted, cx));
                }
                for plugin in plugins {
                    let label = match &plugin.version {
                        Some(version) => format!("{} · {version}", plugin.name),
                        None => plugin.name.clone(),
                    };
                    content = content.child(Self::session_row(
                        if plugin.enabled {
                            ui::t("Enabled")
                        } else {
                            ui::t("Disabled")
                        },
                        label,
                    ));
                }
            }
            Outcome::Renamed(entry) | Outcome::ArchiveChanged(entry) => {
                content = content.child(operation_text(
                    format!("{} · {}", ui::t("Saved"), entry.title()),
                    Color::Success,
                    cx,
                ));
            }
            Outcome::Reverted => {
                content = content.child(operation_text(
                    ui::t("History changed. Reopen this session."),
                    Color::Success,
                    cx,
                ));
            }
            Outcome::Unconfirmed => {
                content = content.child(operation_text(
                    ui::t("Result unconfirmed. Reopen and verify before retrying."),
                    Color::Warning,
                    cx,
                ));
            }
        }
        content
    }
}

fn operation_button(
    id: &'static str,
    label: &'static str,
    request: Request,
    cx: &Context<ThreadView>,
) -> Button {
    Button::new(id, label)
        .label_size(LabelSize::Small)
        .tab_index(0isize)
        .on_click(cx.listener(move |this, _, window, cx| {
            this.run_operation(Operation::Request(request.clone()), window, cx);
        }))
}

fn operation_text(text: impl Into<SharedString>, color: Color, cx: &App) -> Div {
    div()
        .min_w_0()
        .w_full()
        .text_ui_sm(cx)
        .text_color(color.color(cx))
        .child(text.into())
}

fn operation_input(
    editor: &Entity<Editor>,
    label: &'static str,
    request: impl Fn(String) -> Request + 'static,
    cx: &Context<ThreadView>,
) -> Div {
    let editor = editor.clone();
    h_flex()
        .min_w_0()
        .gap_1()
        .child(
            div()
                .min_w_0()
                .flex_1()
                .px_1p5()
                .py_1()
                .rounded_md()
                .bg(cx.theme().colors().element_background)
                .child(editor.clone()),
        )
        .child(
            Button::new("session-save", label)
                .label_size(LabelSize::Small)
                .tab_index(0isize)
                .on_click(cx.listener(move |this, _, window, cx| {
                    let text = editor.read(cx).text(cx);
                    if text.trim().is_empty() {
                        editor.focus_handle(cx).focus(window, cx);
                        return;
                    }
                    this.run_operation(Operation::Request(request(text)), window, cx);
                })),
        )
}

#[cfg(feature = "test-support")]
impl ThreadView {
    pub fn has_session_history_page(&self) -> bool {
        self.details.as_ref().is_some_and(|details| {
            matches!(details.operations.result.as_ref(), Some(Outcome::History { entries, .. }) if !entries.is_empty())
        })
    }
}
