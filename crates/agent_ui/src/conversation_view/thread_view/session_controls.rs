use super::*;

#[derive(Default)]
pub(super) struct SessionDetails {
    quota: Vec<String>,
    loading: Option<Task<()>>,
    auth_observer: Option<Task<()>>,
    can_refresh: bool,
    show_tools: bool,
}

impl ThreadView {
    pub(super) fn render_full_access_control(&self, cx: &Context<Self>) -> Option<AnyElement> {
        let thread = self.as_native_thread(cx)?.read(cx);
        let enabled = thread.full_access_enabled(cx);
        let available = thread.can_enable_full_access(cx);
        let (label, icon, color, tooltip) = if enabled {
            (
                ui::t("Full Access"),
                IconName::LockOff,
                Color::Warning,
                ui::t("Restore default permissions for this thread"),
            )
        } else {
            (
                ui::t("Default Permissions"),
                IconName::UserCheck,
                Color::Muted,
                if available {
                    ui::t("Enable full access for this thread")
                } else {
                    ui::t("Full access requires a trusted local project that is not shared.")
                },
            )
        };
        Some(
            Button::new("thread-full-access", label)
                .label_size(LabelSize::Small)
                .start_icon(Icon::new(icon).size(IconSize::Small).color(color))
                .color(color)
                .when(enabled, |button| {
                    button.style(ButtonStyle::Tinted(TintColor::Warning))
                })
                .aria_label(label)
                .aria_description(tooltip)
                .tooltip(Tooltip::text(tooltip))
                .tab_index(0isize)
                .disabled(!available)
                .on_click(cx.listener(|this, _, window, cx| this.toggle_full_access(window, cx)))
                .into_any_element(),
        )
    }

    pub(crate) fn toggle_full_access(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(thread) = self.as_native_thread(cx) else {
            return;
        };
        if thread.read(cx).full_access_enabled(cx) {
            thread.update(cx, |thread, cx| thread.revoke_full_access(cx));
            self.message_editor.focus_handle(cx).focus(window, cx);
            return;
        }
        if !self.owns_composer(cx) {
            return;
        }
        let Some(request) = thread.update(cx, |thread, cx| thread.request_full_access(cx)) else {
            return;
        };
        let answer = window.prompt(
            gpui::PromptLevel::Warning,
            ui::t("Enable full access for this thread?"),
            Some(ui::t("Luma Agent can run commands, change or delete files, and use MCP tools to send data or change external systems. It can access specific hosts and write to selected folders outside the project, including their contents. Without a sandbox, commands can have wider access.\n\nOnly new tool calls in this thread are affected. Deny rules, required confirmations and requests to remove sandbox limits still apply.")),
            &[
                gpui::PromptButton::cancel(ui::t("Cancel")),
                gpui::PromptButton::new(ui::t("Enable Full Access")),
            ],
            cx,
        );
        let thread = thread.downgrade();
        cx.spawn(async move |this, cx| {
            let approved = matches!(answer.await, Ok(1))
                && this
                    .update(cx, |this, cx| {
                        this.owns_composer(cx)
                            && this
                                .as_native_thread(cx)
                                .is_some_and(|current| current.entity_id() == thread.entity_id())
                    })
                    .unwrap_or(false);
            if let Some(thread) = thread.upgrade() {
                thread.update(cx, |thread, cx| {
                    thread.resolve_full_access(request, approved, cx)
                });
            }
        })
        .detach();
    }

    pub(super) fn toggle_details(&mut self, cx: &mut Context<Self>) {
        if self.details.take().is_none() {
            self.checks.visible = None;
            self.details = Some(SessionDetails::default());
            self.refresh_quota(cx);
        }
        cx.notify();
    }

    fn refresh_quota(&mut self, cx: &mut Context<Self>) {
        let Some(details) = &mut self.details else {
            return;
        };
        let Some(request) = self.thread.read(cx).connection().quota_status(cx) else {
            return;
        };
        details.can_refresh = true;
        details.quota.clear();
        // A retained thread may outlive its account, even if its transport doesn't change.
        details.auth_observer =
            self.thread
                .read(cx)
                .connection()
                .auth_status()
                .map(|mut status| {
                    drop(status.borrow());
                    cx.spawn(async move |this, cx| {
                        if status.changed().await.is_ok() {
                            this.update(cx, |view, cx| {
                                view.details = None;
                                cx.notify();
                            })
                            .log_err();
                        }
                    })
                });
        details.loading = Some(cx.spawn(async move |this, cx| {
            let quota = match request.await {
                Ok(lines) => lines,
                Err(error) if error.is::<acp_thread::AuthRequired>() => {
                    vec![ui::t("Authentication Required").to_owned()]
                }
                Err(error) => {
                    let message = error.to_string();
                    let known = [
                        ui::t("Quota exceeded"),
                        ui::t("Quota request timed out"),
                        ui::t("Disconnected"),
                    ];
                    vec![if known.contains(&message.as_str()) {
                        message
                    } else {
                        ui::t("Failed to load quota").to_owned()
                    }]
                }
            };
            this.update(cx, |this, cx| {
                if let Some(details) = &mut this.details {
                    details.quota = quota;
                    details.loading = None;
                    cx.notify();
                }
            })
            .log_err();
        }));
        cx.notify();
    }

    pub(super) fn render_session_details(&self, cx: &Context<Self>) -> Option<AnyElement> {
        let details = self.details.as_ref()?;
        let thread = self.thread.read(cx);
        let connection = thread.connection();
        let native = self.as_native_thread(cx);
        let executor = if native.is_some() {
            self.agent_display_name.to_string()
        } else {
            let protocol = match connection.protocol_version() {
                Some(ProtocolVersion::V2) => "ACP v2",
                Some(ProtocolVersion::V1) => "ACP v1",
                _ => "ACP",
            };
            format!("{} · {protocol}", self.agent_display_name)
        };
        let selected = |category| {
            self.config_options_view
                .as_ref()
                .and_then(|config| config.read(cx).selected_label(category))
        };
        let model = native
            .as_ref()
            .and_then(|thread| thread.read(cx).model())
            .map(|model| format!("{} · {}", model.provider_name.0, model.name.0))
            .or_else(|| selected(acp_v2::SessionConfigOptionCategory::Model))
            .or_else(|| self.current_model_id(cx));
        let row = |title: &'static str, value: String| {
            h_flex()
                .w_full()
                .gap_2()
                .justify_between()
                .child(Label::new(title).size(LabelSize::Small).color(Color::Muted))
                .child(
                    div()
                        .min_w_0()
                        .child(Label::new(value).size(LabelSize::Small).truncate()),
                )
        };
        let usage = thread.token_usage();
        let quota = if details.loading.is_some() {
            ui::t("Loading…").to_owned()
        } else if details.quota.is_empty() {
            ui::t("Not reported").to_owned()
        } else {
            details.quota.join("\n")
        };
        let capabilities = self.session_capabilities.read();
        let tools = native
            .as_ref()
            .map(|thread| thread.read(cx).available_tool_names(cx));
        let count = format!(
            "{} · {}",
            capabilities.available_commands().len(),
            capabilities.available_skills().len()
        );
        Some(
            v_flex()
                .id("session-details")
                .debug_selector(|| "session-details".into())
                .mx_2()
                .min_h_0()
                .max_h(relative(0.42))
                .overflow_y_scroll()
                .border_t_1()
                .border_color(cx.theme().colors().border_variant)
                .px_2()
                .py_1p5()
                .gap_1()
                .child(
                    h_flex()
                        .gap_1p5()
                        .child(
                            Icon::new(self.agent_icon)
                                .color(Color::Muted)
                                .size(IconSize::Small),
                        )
                        .child(
                            div().flex_1().min_w_0().child(
                                Label::new(executor)
                                    .weight(gpui::FontWeight::MEDIUM)
                                    .truncate(),
                            ),
                        )
                        .when(details.can_refresh && details.loading.is_none(), |header| {
                            header.child(
                                IconButton::new("reload-quota", IconName::RotateCw)
                                    .icon_size(IconSize::Small)
                                    .tooltip(Tooltip::text(ui::t("Refresh quota")))
                                    .on_click(cx.listener(|this, _, _, cx| this.refresh_quota(cx))),
                            )
                        })
                        .child(
                            IconButton::new("close-details", IconName::Close)
                                .icon_size(IconSize::Small)
                                .tooltip(Tooltip::text(ui::t("Close")))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.toggle_details(cx);
                                    this.message_editor.focus_handle(cx).focus(window, cx);
                                })),
                        ),
                )
                .when_some(connection.agent_version(), |panel, version| {
                    panel.child(row(ui::t("Agent version"), version.to_string()))
                })
                .child(row(ui::t("Model"),model.unwrap_or_else(||ui::t("Not selected").to_owned())))
                .child(self.render_enhancement_settings(cx))
                .when_some(
                    selected(acp_v2::SessionConfigOptionCategory::Mode)
                        .or_else(|| self.current_mode_id(cx).map(|mode| mode.to_string())),
                    |panel, mode| {
                        let mode = match mode.as_str() {
                            "write" if native.is_some()=>ui::t("Write").to_owned(),
                            "ask" if native.is_some()=>ui::t("Ask").to_owned(),
                            "minimal" if native.is_some()=>ui::t("Minimal").to_owned(),
                            _=>mode,
                        };
                        panel.child(row(ui::t("Mode"),mode))
                    },
                )
                .when_some(
                    usage.and_then(|usage| usage.used_tokens.zip(usage.max_tokens)),
                    |panel, (used, max)| {
                        panel.child(row(ui::t("Context"), format!("{used} / {max}")))
                    },
                )
                .when(native.is_none(), |panel| {
                    let mut features = Vec::new();
                    if connection.supports_load_session() {
                        features.push(ui::t("History"));
                    }
                    if connection.supports_resume_session() {
                        features.push(ui::t("Resume"));
                    }
                    if connection.supports_fork_session() {
                        features.push(ui::t("Fork"));
                    }
                    if capabilities.supports_images() {
                        features.push(ui::t("Images"));
                    }
                    panel.when(!features.is_empty(), |panel| {
                        panel.child(row(ui::t("Capabilities"), features.join(" · ")))
                    })
                })
                .child(row(ui::t("Commands · Skills"), count))
                .child(
                    h_flex()
                        .w_full()
                        .items_start()
                        .gap_2()
                        .child(
                            Label::new(ui::t("Account quota"))
                                .size(LabelSize::Small)
                                .color(Color::Muted),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_right()
                                .child(Label::new(quota).size(LabelSize::Small)),
                        ),
                )
                .when_some(native.as_ref(), |panel,thread| {
                    let project = thread.read(cx).project_context().read(cx);
                    let sources = project.rules_files().chain(project.memory_file.iter())
                        .map(|rule|rule.path_in_worktree.as_unix_str()).join(" · ");
                    panel.when(!sources.is_empty(), |panel|panel.child(row(ui::t("Instructions"),sources)))
                        .when(project.rules_root.is_some(), |panel|panel.child(
                            Button::new("edit-agent-memory", ui::t("Project memory"))
                                .label_size(LabelSize::Small)
                                .start_icon(Icon::new(IconName::Book).size(IconSize::Small))
                                .tooltip(Tooltip::text(ui::t("Edit .luma/memory.md. Saved notes are included in future requests for this project.")))
                                .on_click(cx.listener(|this,_,window,cx| {
                                    let Some(thread) = this.as_native_thread(cx) else {return};
                                    let Some(path) = agent::session_memory_path(&thread, cx) else {
                                        this.handle_thread_error(anyhow!("{}",ui::t("Project memory is unavailable for this folder.")),cx);
                                        return;
                                    };
                                    if let Some(task) = this.workspace.update(cx, |workspace,cx|workspace.open_path(path,None,true,window,cx)).log_err() {
                                        task.detach_and_log_err(cx);
                                    }
                                }))
                        ))
                })
                .child(h_flex().flex_wrap().gap_1().children(
                    [PromptLocalCommand::Review,PromptLocalCommand::Test,PromptLocalCommand::Debug,PromptLocalCommand::Quality,PromptLocalCommand::Database,PromptLocalCommand::Verify]
                        .into_iter().filter(|command|match command {
                            PromptLocalCommand::Verify=>self.browser_available(cx),
                            PromptLocalCommand::Database=>cx.build_action("database::ToggleFocus",None).is_ok(),
                            PromptLocalCommand::Quality=>cx.build_action("code_quality::ToggleFocus",None).is_ok(),
                            _=>true,
                        }).map(|command|{
                            IconButton::new(command.keyword(),command.icon())
                                .icon_size(IconSize::Small).icon_color(Color::Muted)
                                .tooltip(Tooltip::text(command.label()))
                                .on_click(cx.listener(move|this,_,window,cx|{
                                    match command {
                                        PromptLocalCommand::Database=>this.open_integration("database::ToggleFocus",window,cx),
                                        PromptLocalCommand::Quality=>this.open_integration("code_quality::ToggleFocus",window,cx),
                                        _=>this.toggle_checks(command,window,cx),
                                    }
                                }))
                        })
                ))
                .when_some(tools, |panel, tools| {
                    panel
                        .child(
                            Button::new(
                                "available-tools",
                                format!("{} ({})", ui::t("Available Tools"), tools.len()),
                            )
                            .start_icon(
                                Icon::new(if details.show_tools {
                                    IconName::ChevronDown
                                } else {
                                    IconName::ChevronRight
                                })
                                .size(IconSize::Small),
                            )
                            .label_size(LabelSize::Small)
                            .disabled(tools.is_empty())
                            .on_click(cx.listener(|this, _, _, cx| {
                                if let Some(details) = &mut this.details {
                                    details.show_tools = !details.show_tools;
                                    cx.notify();
                                }
                            })),
                        )
                        .when(details.show_tools, |panel| {
                            panel.child(
                                Label::new(tools.iter().join(" · "))
                                    .size(LabelSize::Small)
                                    .color(Color::Muted),
                            )
                        })
                })
                .into_any_element(),
        )
    }
}

impl ThreadView {
    pub(super) fn can_run_work_action(&self, cx: &App) -> bool {
        let thread = self.thread.read(cx);
        !self.is_loading_contents
            && !self.has_queued_messages()
            && !self.show_external_source_prompt_warning
            && !thread.has_unsettled_submissions()
            && thread.status() == ThreadStatus::Idle
            && !thread.is_waiting_for_confirmation()
            && !self.message_editor.read(cx).editor().read(cx).read_only(cx)
            && self
                .as_native_thread(cx)
                .is_some_and(|native| native.read(cx).can_change_plan())
    }
}

mod work_steps;
