use super::*;
use acp_v2::PermissionOptionKind;

#[derive(PartialEq)]
struct Review {
    owner: gpui::EntityId,
    active_view: Option<gpui::EntityId>,
    selection: Option<PermissionSelection>,
    description: String,
    resource: Option<ReviewedTool>,
}

#[derive(PartialEq)]
struct ReviewedTool {
    id: acp_v2::ToolCallId,
    input: Option<serde_json::Value>,
    locations: Vec<ToolCallLocation>,
    content: String,
    sandbox: Option<SandboxAuthorizationDetails>,
    fallback: Option<SandboxFallbackAuthorizationDetails>,
}

enum Decision {
    Submit,
    Confirm(Box<Review>),
}

fn turn_scope(request: &acp_v2::RequestPermissionRequest) -> bool {
    request
        .meta
        .as_ref()
        .and_then(|meta| meta.get("luma.turnScope"))
        .is_some_and(|value| value == true)
}

pub(super) fn native_tool_id(
    thread: &AcpThread,
    request: &acp_v2::RequestPermissionRequest,
) -> Option<acp_v2::ToolCallId> {
    agent_servers::NativeProvider::from_id(&thread.connection().agent_id())?;
    let id = request.meta.as_ref()?.get("luma.toolCallId")?.as_str()?;
    Some(acp_v2::ToolCallId::new(id))
}

pub(super) fn native_anchor(
    thread: &AcpThread,
    request: &acp_v2::RequestPermissionRequest,
) -> Option<usize> {
    if request.session_id != *thread.session_id() || request.subject.is_some() {
        return None;
    }
    agent_servers::NativeProvider::from_id(&thread.connection().agent_id())?;
    let index = usize::try_from(request.meta.as_ref()?.get("luma.afterEntry")?.as_u64()?).ok()?;
    thread.entries().get(index)?;
    Some(index)
}

fn permission_resources(tool: &ToolCall, cx: &App) -> Vec<String> {
    let mut lines = vec![tool.label.read(cx).source().to_string()];
    lines.extend(
        tool.locations
            .iter()
            .map(|location| location.path.display().to_string()),
    );
    if let Some(details) = &tool.sandbox_authorization_details {
        lines.extend(details.command.clone());
        lines.extend(details.network_hosts.iter().cloned());
        lines.extend(
            details
                .write_paths
                .iter()
                .map(|path| path.canonical_or_requested().display().to_string()),
        );
        if details.network_all_hosts {
            lines.push(ui::t("any host").to_owned());
        }
        if details.allow_fs_write_all {
            lines.push(ui::t("Write access to all files").to_owned());
        }
        if details.unsandboxed {
            lines.push(ui::t("Runs without the OS sandbox").to_owned());
        }
    }
    if let Some(details) = &tool.sandbox_fallback_authorization_details {
        lines.extend(details.command.clone());
        lines.push(ui::t("Runs without the OS sandbox").to_owned());
    }
    lines
}

impl ThreadView {
    pub(super) fn with_pending_approvals(
        &self,
        index: usize,
        entry: AnyElement,
        cx: &Context<Self>,
    ) -> AnyElement {
        let Some(requests) = self
            .conversation
            .read(cx)
            .permission_requests
            .get(&self.session_id)
        else {
            return entry;
        };
        let thread = self.thread.read(cx);
        let mut cards = requests
            .iter()
            .filter_map(|id| {
                let request = thread.permission_request(*id)?.generic_request()?;
                (native_anchor(thread, request) == Some(index)).then(|| {
                    self.render_generic_permission_card(
                        self.session_id.clone(),
                        *id,
                        request,
                        None,
                        cx,
                    )
                })
            })
            .peekable();
        if cards.peek().is_none() {
            return entry;
        }
        v_flex()
            .w_full()
            .min_w_0()
            .child(entry)
            .child(v_flex().mx_4().my_2().gap_2().children(cards))
            .into_any()
    }

    pub(super) fn sandbox_confusables_block_allow(&self, tool: &ToolCall, cx: &App) -> bool {
        self.confusables_block_allow(self.thread.entity_id(), tool, cx)
    }

    fn confusables_block_allow(&self, owner: gpui::EntityId, tool: &ToolCall, cx: &App) -> bool {
        let Some(details) = tool.sandbox_authorization_details.as_ref() else {
            return false;
        };
        Self::confusable_warning_enabled(cx)
            && !Self::sandbox_confusable_findings(details).is_empty()
            && !tool.authorization_id().is_some_and(|id| {
                self.conversation
                    .read(cx)
                    .acknowledged_confusable_warnings
                    .get(&id)
                    .is_some_and(|(thread, resource)| *thread == owner && resource == details)
            })
    }

    fn approval_decision(
        &self,
        session: &acp_v2::SessionId,
        id: PermissionRequestId,
        outcome: &SelectedPermissionOutcome,
        cx: &App,
    ) -> Option<Decision> {
        let conversation = self.conversation.read(cx);
        let owner = conversation.thread(session)?;
        let thread = owner.read(cx);
        if thread.session_id() != session {
            return None;
        }
        let request = thread.permission_request(id)?;
        let generic = request.generic_request();
        let (option, tool) = if let Some(generic) = generic {
            let option = generic
                .options
                .iter()
                .find(|option| option.option_id == outcome.option_id)?;
            (
                option,
                Self::permission_tool_call(thread, generic).map(|(_, tool)| tool),
            )
        } else {
            let option = request
                .legacy_options()?
                .option_for_id(&outcome.option_id)?;
            let (_, tool) = thread.tool_call(request.legacy_tool_call_id()?)?;
            if tool.authorization_id() != Some(id) {
                return None;
            }
            (option, Some(tool))
        };
        if option.kind != outcome.option_kind {
            return None;
        }
        if !matches!(
            option.kind,
            PermissionOptionKind::AllowOnce | PermissionOptionKind::AllowAlways
        ) {
            return Some(Decision::Submit);
        }
        if tool.is_some_and(|tool| self.confusables_block_allow(owner.entity_id(), tool, cx)) {
            return None;
        }

        let persistent = option.kind == PermissionOptionKind::AllowAlways;
        let turn = generic.is_some_and(turn_scope);
        let escalation = tool.is_some_and(|tool| {
            tool.sandbox_authorization_details
                .as_ref()
                .is_some_and(|details| {
                    details.unsandboxed || details.allow_fs_write_all || details.network_all_hosts
                })
                || (tool.sandbox_fallback_authorization_details.is_some()
                    && option.option_id.0.as_ref() != acp_thread::SANDBOX_FALLBACK_RETRY_OPTION_ID)
        });
        if !persistent && !turn && !escalation && outcome.params.is_none() {
            return Some(Decision::Submit);
        }

        let scope = if turn {
            ui::t("This grant covers subsequent actions in this turn.")
        } else if persistent {
            ui::t("The agent will remember this permission for future actions.")
        } else {
            ui::t("This action requests elevated access.")
        };
        let mut lines = vec![
            scope.to_owned(),
            format!("{} · {session}", self.agent_display_name),
            option.name.clone(),
        ];
        if let Some(acp_thread::SelectedPermissionParams::Terminal { patterns }) = &outcome.params {
            lines.extend(patterns.iter().cloned());
        }
        if let Some(request) = generic {
            lines.push(request.title.clone());
            if let Some(acp_v2::RequestPermissionSubject::Command(command)) = &request.subject {
                lines.push(command.cwd.0.display().to_string());
                lines.push(command.command.clone());
            }
            lines.extend(request.description.clone());
        }
        let resource = tool.map(|tool| {
            lines.extend(permission_resources(tool, cx));
            ReviewedTool {
                id: tool.id.clone(),
                input: tool.raw_input.clone(),
                locations: tool.locations.clone(),
                content: tool.to_markdown(cx),
                sandbox: tool.sandbox_authorization_details.clone(),
                fallback: tool.sandbox_fallback_authorization_details.clone(),
            }
        });
        Some(Decision::Confirm(Box::new(Review {
            owner: owner.entity_id(),
            active_view: self
                .server_view
                .upgrade()
                .and_then(|server| server.read(cx).active_thread().map(|view| view.entity_id())),
            selection: conversation.permission_selections.get(&id).cloned(),
            description: lines.join("\n"),
            resource,
        })))
    }

    pub fn authorize_permission_request(
        &mut self,
        session_id: acp_v2::SessionId,
        request_id: PermissionRequestId,
        outcome: SelectedPermissionOutcome,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.confirming_permission.is_some()
            && matches!(
                outcome.option_kind,
                PermissionOptionKind::AllowOnce | PermissionOptionKind::AllowAlways
            )
        {
            return;
        }
        let Some(decision) = self.approval_decision(&session_id, request_id, &outcome, cx) else {
            return;
        };
        match decision {
            Decision::Submit => self.submit_approval(session_id, request_id, outcome, window, cx),
            Decision::Confirm(review) => {
                self.confirming_permission = Some(request_id);
                let answer = window.prompt(
                    gpui::PromptLevel::Warning,
                    ui::t("Confirm elevated access?"),
                    Some(&review.description),
                    &[
                        gpui::PromptButton::cancel(ui::t("Cancel")),
                        gpui::PromptButton::new(ui::t("Confirm access")),
                    ],
                    cx,
                );
                cx.spawn_in(window, async move |this, cx| {
                    let accepted = matches!(answer.await, Ok(1));
                    this.update_in(cx, |this, window, cx| {
                        this.confirming_permission = None;
                        // A tool ID can be reused, and its resource can change while
                        // the platform's confirmation dialog is open.
                        if accepted
                            && let Some(Decision::Confirm(current)) =
                                this.approval_decision(&session_id, request_id, &outcome, cx)
                            && current == review
                        {
                            this.submit_approval(session_id, request_id, outcome, window, cx);
                        }
                        cx.notify();
                    })
                    .log_err();
                })
                .detach();
                cx.notify();
            }
        }
    }

    fn submit_approval(
        &mut self,
        session_id: acp_v2::SessionId,
        request_id: PermissionRequestId,
        outcome: SelectedPermissionOutcome,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.conversation.update(cx, |conversation, cx| {
            if conversation
                .permission_request(&session_id, request_id, cx)
                .is_some_and(|request| request.generic_request().is_some())
            {
                conversation.select_permission_option(
                    &session_id,
                    request_id,
                    outcome.option_id,
                    cx,
                );
            } else {
                conversation.authorize_permission_request(session_id, request_id, outcome, cx);
            }
        });
        if self.should_be_following {
            self.workspace
                .update(cx, |workspace, cx| {
                    workspace.follow(CollaboratorId::Agent, window, cx);
                })
                .log_err();
        }
        cx.notify();
    }

    pub fn authorize_pending_tool_call(
        &mut self,
        kind: PermissionOptionKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<()> {
        let (session, request) = self
            .conversation
            .read(cx)
            .pending_permission_request(&self.session_id, cx)?;
        let option = permission_option_for_action(request.legacy_options()?, kind)?;
        self.authorize_permission_request(
            session,
            request.id,
            SelectedPermissionOutcome::new(option.option_id.clone(), option.kind.clone()),
            window,
            cx,
        );
        Some(())
    }

    pub(super) fn authorize_with_granularity(
        &mut self,
        session_id: acp_v2::SessionId,
        request_id: PermissionRequestId,
        is_allow: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<()> {
        let conversation = self.conversation.read(cx);
        let request = conversation.permission_request(&session_id, request_id, cx)?;
        let outcome = resolve_outcome_from_selection(
            request.legacy_options()?,
            conversation.permission_selections.get(&request_id),
            is_allow,
        )?;
        self.authorize_permission_request(session_id, request_id, outcome, window, cx);
        Some(())
    }
}
