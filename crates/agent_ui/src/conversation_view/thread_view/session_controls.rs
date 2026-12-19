use super::*;

#[derive(Default, PartialEq, Eq, Clone, Copy)]
enum SessionSection {
    #[default]
    Overview,
    Context,
    Usage,
}

#[derive(Default)]
pub(super) struct SessionDetails {
    quota: Vec<String>,
    account: Option<language_model::AccountQuota>,
    quota_source: Option<QuotaSource>,
    _provider_subscription: Option<Subscription>,
    loading: Option<Task<()>>,
    auth_observer: Option<Task<()>>,
    can_refresh: bool,
    show_tools: bool,
    show_skills: bool,
    section: SessionSection,
}

struct QuotaSource {
    provider: std::sync::Arc<dyn LanguageModelProvider>,
    generation: u64,
    authenticated: bool,
}

impl PartialEq for QuotaSource {
    fn eq(&self, other: &Self) -> bool {
        std::sync::Arc::ptr_eq(&self.provider, &other.provider)
            && self.generation == other.generation
            && self.authenticated == other.authenticated
    }
}

impl ThreadView {
    fn permission_option(
        full: bool,
        selected: bool,
        disabled: bool,
        width: Pixels,
        cx: &App,
    ) -> AnyElement {
        let (title, icon, hint) = if full {
            let hint = if disabled {
                ui::t("Full access requires a trusted local project that is not shared.")
            } else {
                ui::t(
                    "Allow commands, file changes and network access for this thread. Deny rules still apply.",
                )
            };
            (ui::t("Full Access"), IconName::AgentShieldAlert, hint)
        } else {
            (
                ui::t("Default Permissions"),
                IconName::AgentHand,
                ui::t("Use the configured tool rules and approval prompts."),
            )
        };
        let color = if disabled {
            Color::Disabled
        } else if full {
            Color::Warning
        } else {
            Color::Default
        };
        h_flex()
            .debug_selector(move || {
                if full {
                    "access-full".into()
                } else {
                    "access-default".into()
                }
            })
            .w(width)
            .min_w_0()
            .py_1p5()
            .gap_2()
            .items_start()
            .child(
                div()
                    .pt_0p5()
                    .child(Icon::new(icon).color(color).size(IconSize::Medium)),
            )
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_0p5()
                    .child(
                        Label::new(title)
                            .weight(gpui::FontWeight::MEDIUM)
                            .color(color),
                    )
                    .child(
                        div()
                            .text_ui_sm(cx)
                            .text_color(cx.theme().colors().text_muted)
                            .child(hint),
                    ),
            )
            .child(div().w_4().flex_none().when(selected, |slot| {
                slot.child(
                    Icon::new(IconName::Check)
                        .color(Color::Accent)
                        .size(IconSize::Medium),
                )
            }))
            .into_any_element()
    }

    pub(super) fn render_full_access_control(&self, cx: &Context<Self>) -> Option<AnyElement> {
        let native = self.as_native_thread(cx)?;
        let enabled = native.read(cx).full_access_enabled(cx);
        let label = if enabled {
            ui::t("Full Access")
        } else {
            ui::t("Default Permissions")
        };
        let color = if enabled {
            Color::Warning
        } else {
            Color::Muted
        };
        let icon = if enabled {
            IconName::AgentShieldAlert
        } else {
            IconName::AgentHand
        };
        let owner = cx.weak_entity();
        let thread_id = native.entity_id();
        let trigger = Button::new("thread-full-access", label)
            .label_size(LabelSize::Small)
            .size(ButtonSize::Medium)
            .start_icon(Icon::new(icon).size(IconSize::Medium).color(color))
            .end_icon(
                Icon::new(IconName::ChevronDown)
                    .size(IconSize::XSmall)
                    .color(color),
            )
            .color(color)
            .when(enabled, |button| {
                button.style(ButtonStyle::Tinted(TintColor::Warning))
            })
            .aria_label(label)
            .aria_description(ui::t("Permissions for this thread"))
            .tab_index(0isize);
        let picker = PopoverMenu::new("thread-permissions-menu")
            .trigger_with_tooltip(trigger, Tooltip::text(ui::t("Permissions for this thread")))
            .anchor(gpui::Anchor::BottomLeft)
            .offset(gpui::point(px(0.), px(-5.)))
            .menu(move |window, cx| {
                let owner = owner.clone();
                let thread = owner
                    .read_with(cx, |view, cx| view.as_native_thread(cx))
                    .ok()??;
                if thread.entity_id() != thread_id {
                    return None;
                }
                let enabled = thread.read(cx).full_access_enabled(cx);
                let available = thread.read(cx).can_enable_full_access(cx);
                let width = (window.viewport_size().width - px(44.)).clamp(px(180.), px(308.));
                Some(ContextMenu::build(window, cx, move |menu, _, _| {
                    let mut menu = menu.header(ui::t("Permissions for this thread"));
                    for full in [false, true] {
                        let selected = enabled == full;
                        let disabled = full && !available && !selected;
                        let owner = owner.clone();
                        menu = menu
                            .custom_entry(
                                move |_, cx| {
                                    Self::permission_option(full, selected, disabled, width, cx)
                                },
                                move |window, cx| {
                                    if disabled || selected {
                                        return;
                                    }
                                    owner
                                        .update(cx, |view, cx| {
                                            // A stale menu must not invert a later revocation or grant a new thread access.
                                            if let Some(thread) = view.as_native_thread(cx)
                                                && thread.entity_id() == thread_id
                                                && thread.read(cx).full_access_enabled(cx) != full
                                            {
                                                view.toggle_full_access(window, cx);
                                            }
                                        })
                                        .log_err();
                                },
                            )
                            .selectable(!disabled);
                    }
                    menu.separator().action_with_icon(
                        ui::t("Tool Permissions"),
                        IconName::Settings,
                        Box::new(zed_actions::OpenSettingsAt {
                            path: "agent.tool_permissions".to_string(),
                            target: None,
                        }),
                    )
                }))
            });
        Some(
            div()
                .debug_selector(|| "composer-permissions".into())
                .child(picker)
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
            let mut details = SessionDetails::default();
            if self.as_native_thread(cx).is_some() {
                details._provider_subscription = Some(cx.subscribe(
                    &LanguageModelRegistry::global(cx),
                    |this, _, _: &language_model::Event, cx| this.sync_quota_source(cx),
                ));
            }
            self.details = Some(details);
        }
        cx.notify();
    }

    fn quota_source(&self, cx: &App) -> Option<QuotaSource> {
        let thread = self.as_native_thread(cx)?;
        let model = thread.read(cx).model()?;
        let provider = LanguageModelRegistry::read_global(cx).provider(&model.provider_id())?;
        Some(QuotaSource {
            generation: provider.quota_generation(cx)?,
            authenticated: provider.is_authenticated(cx),
            provider,
        })
    }

    pub(super) fn sync_quota_source(&mut self, cx: &mut Context<Self>) {
        if let Some(details) = &self.details
            && details.section == SessionSection::Usage
            && details.quota_source != self.quota_source(cx)
        {
            self.refresh_quota(cx);
        }
    }

    fn refresh_quota(&mut self, cx: &mut Context<Self>) {
        let native = self.as_native_thread(cx).is_some();
        let source = self.quota_source(cx);
        let Some(details) = &mut self.details else {
            return;
        };
        details.loading = None;
        details.auth_observer = None;
        details.quota_source = source;
        details.account = None;
        details.can_refresh = false;
        details.quota.clear();
        cx.notify();
        if native {
            let Some(source) = &details.quota_source else {
                return;
            };
            details.can_refresh = true;
            if !source.authenticated {
                details
                    .quota
                    .push(ui::t("Authentication Required").to_owned());
                return;
            }
            let request = source.provider.account_quota(cx);
            details.loading = Some(cx.spawn(async move |this, cx| {
                let result = request.await;
                this.update(cx, |this, cx| {
                    let current = this.quota_source(cx);
                    if let Some(details) = &mut this.details {
                        details.loading = None;
                        if current == details.quota_source {
                            match result {
                                Ok(quota) => details.account = Some(quota),
                                Err(error) => {
                                    use language_model::QuotaError;
                                    let message = match error {
                                        QuotaError::SignInRequired => {
                                            ui::t("Authentication Required")
                                        }
                                        QuotaError::TimedOut => ui::t("Quota request timed out"),
                                        QuotaError::Unavailable => ui::t("Failed to load quota"),
                                    };
                                    details.quota.push(message.to_owned());
                                }
                            }
                        }
                        cx.notify();
                    }
                })
                .log_err();
            }));
            return;
        }
        let Some(request) = self.thread.read(cx).connection().quota_status(cx) else {
            return;
        };
        details.can_refresh = true;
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

    fn render_recent_activity(&self, cx: &Context<Self>) -> Option<Div> {
        let entries = self.thread.read(cx).entries();
        let mut recent = entries
            .iter()
            .enumerate()
            .rev()
            .filter_map(|(index, entry)| {
                let AgentThreadEntry::ToolCall(tool) = entry else {
                    return None;
                };
                Some((index, tool))
            })
            .take(6)
            .collect::<Vec<_>>();
        if recent.is_empty() {
            return None;
        }
        recent.reverse();
        Some(
            v_flex()
                .gap_1()
                .pt_2()
                .border_t_1()
                .border_color(cx.theme().colors().border_variant)
                .child(
                    h_flex()
                        .gap_1p5()
                        .child(
                            Icon::new(IconName::AgentTrace)
                                .color(Color::Muted)
                                .size(IconSize::Small),
                        )
                        .child(
                            Label::new(ui::t("Recent activity"))
                                .size(LabelSize::Small)
                                .color(Color::Muted),
                        ),
                )
                .children(recent.into_iter().map(|(index, tool)| {
                    let (icon, color, status) = match tool.status() {
                        ToolCallStatus::Completed => {
                            (IconName::Check, Color::Success, ui::t("Completed"))
                        }
                        ToolCallStatus::Failed => {
                            (IconName::XCircle, Color::Error, ui::t("Failed"))
                        }
                        ToolCallStatus::WaitingForConfirmation => (
                            IconName::AgentApproval,
                            Color::Warning,
                            ui::t("Awaiting Confirmation"),
                        ),
                        ToolCallStatus::Rejected => {
                            (IconName::Lock, Color::Warning, ui::t("Rejected"))
                        }
                        ToolCallStatus::Canceled => {
                            (IconName::Close, Color::Muted, ui::t("Canceled"))
                        }
                        ToolCallStatus::Paused => (IconName::Clock, Color::Muted, ui::t("Paused")),
                        ToolCallStatus::Pending => {
                            (IconName::Clock, Color::Muted, ui::t("Pending"))
                        }
                        ToolCallStatus::InProgress => {
                            (IconName::AgentActivity, Color::Accent, ui::t("Running"))
                        }
                    };
                    let title = match tool.kind() {
                        acp_v2::ToolKind::Execute => command_summary(tool.label.read(cx).source()),
                        _ => tool_summary::tool_summary(tool, cx)
                            .unwrap_or_else(|| ui::t("Tool call").to_string()),
                    };
                    let id = tool.id.clone();
                    let label = format!("{title} · {status}");
                    ButtonLike::new(("session-tool", index))
                        .size(ButtonSize::Medium)
                        .full_width()
                        .tab_index(0isize)
                        .aria_label(label.clone())
                        .tooltip(Tooltip::text(label))
                        .child(
                            h_flex()
                                .w_full()
                                .gap_2()
                                .min_w_0()
                                .text_left()
                                .child(Icon::new(icon).color(color).size(IconSize::Small))
                                .child(
                                    div()
                                        .min_w_0()
                                        .flex_1()
                                        .child(Label::new(title).size(LabelSize::Small).truncate()),
                                )
                                .child(
                                    Icon::new(IconName::ChevronRight)
                                        .size(IconSize::XSmall)
                                        .color(Color::Muted),
                                ),
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if let Some((target, _)) = this.thread.read(cx).tool_call(&id) {
                                this.activity.reveal(target);
                                this.scroll_to_entry(target, cx);
                            }
                        }))
                })),
        )
    }

    fn session_row(title: &'static str, value: String) -> Div {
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
    }

    fn open_project_memory(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(thread) = self.as_native_thread(cx) else {
            return;
        };
        let Some(path) = agent::session_memory_path(&thread, cx) else {
            self.handle_thread_error(
                anyhow!(
                    "{}",
                    ui::t("Project memory is unavailable for this folder.")
                ),
                cx,
            );
            return;
        };
        if let Some(task) = self
            .workspace
            .update(cx, |workspace, cx| {
                workspace.open_path(path, None, true, window, cx)
            })
            .log_err()
        {
            cx.spawn(async move |this, cx| {
                if let Err(error) = task.await {
                    this.update(cx, |this, cx| this.handle_thread_error(error, cx))
                        .log_err();
                }
            })
            .detach();
        }
    }

    fn render_overview(&self, content: Stateful<Div>, cx: &Context<Self>) -> Stateful<Div> {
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
        let capabilities = self.session_capabilities.read();
        let count = format!(
            "{} · {}",
            capabilities.available_commands().len(),
            capabilities.available_skills().len()
        );
        let mut overview = content
            .child(
                h_flex()
                    .gap_2()
                    .min_w_0()
                    .child(
                        Icon::new(self.agent_icon)
                            .color(Color::Accent)
                            .size(IconSize::Medium),
                    )
                    .child(
                        Label::new(executor)
                            .weight(gpui::FontWeight::MEDIUM)
                            .truncate(),
                    ),
            )
            .when_some(connection.agent_version(), |panel, version| {
                panel.child(Self::session_row(
                    ui::t("Agent version"),
                    version.to_string(),
                ))
            })
            .child(Self::session_row(
                ui::t("Model"),
                model.unwrap_or_else(|| ui::t("Not selected").to_owned()),
            ))
            .child(self.render_enhancement_settings(cx))
            .when_some(
                selected(acp_v2::SessionConfigOptionCategory::Mode)
                    .or_else(|| self.current_mode_id(cx).map(|mode| mode.to_string())),
                |panel, mode| {
                    let mode = native
                        .as_ref()
                        .and_then(|_| {
                            let id = agent_settings::AgentProfileId(mode.as_str().into());
                            AgentSettings::get_global(cx)
                                .profiles
                                .get(&id)
                                .map(|profile| {
                                    crate::profile_selector::profile_display_name(
                                        &id,
                                        &profile.name,
                                    )
                                    .to_string()
                                })
                        })
                        .unwrap_or(mode);
                    panel.child(Self::session_row(ui::t("Mode"), mode))
                },
            );
        if native.is_none() {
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
            if !features.is_empty() {
                overview = overview.child(Self::session_row(
                    ui::t("Capabilities"),
                    features.join(" · "),
                ));
            }
        }
        overview
            .child(Self::session_row(ui::t("Commands · Skills"), count))
            .children(self.render_recent_activity(cx))
            .child(
                h_flex()
                    .flex_wrap()
                    .gap_1()
                    .pt_1()
                    .border_t_1()
                    .border_color(cx.theme().colors().border_variant)
                    .children(
                        [
                            PromptLocalCommand::Review,
                            PromptLocalCommand::Test,
                            PromptLocalCommand::Debug,
                            PromptLocalCommand::Quality,
                            PromptLocalCommand::Database,
                            PromptLocalCommand::Verify,
                        ]
                        .into_iter()
                        .filter(|command| match command {
                            PromptLocalCommand::Verify => self.browser_available(cx),
                            PromptLocalCommand::Database => {
                                cx.build_action("database::ToggleFocus", None).is_ok()
                            }
                            PromptLocalCommand::Quality => {
                                cx.build_action("code_quality::ToggleFocus", None).is_ok()
                            }
                            _ => true,
                        })
                        .map(|command| {
                            Button::new(command.keyword(), command.label())
                                .start_icon(
                                    Icon::new(command.icon())
                                        .size(IconSize::Small)
                                        .color(Color::Muted),
                                )
                                .label_size(LabelSize::Small)
                                .tab_index(0isize)
                                .on_click(cx.listener(move |this, _, window, cx| match command {
                                    PromptLocalCommand::Database => {
                                        this.open_integration("database::ToggleFocus", window, cx)
                                    }
                                    PromptLocalCommand::Quality => this.open_integration(
                                        "code_quality::ToggleFocus",
                                        window,
                                        cx,
                                    ),
                                    _ => this.toggle_checks(command, window, cx),
                                }))
                        }),
                    ),
            )
    }

    fn quota_window(window: &language_model::QuotaWindow, cx: &App) -> Div {
        let duration = match window.duration_seconds {
            Some(18_000) => ui::t("5 hours").to_owned(),
            Some(604_800) => ui::t("Weekly").to_owned(),
            Some(seconds) if seconds % 86400 == 0 => format!("{}d", seconds / 86400),
            Some(seconds) if seconds % 3600 == 0 => format!("{}h", seconds / 3600),
            Some(seconds) if seconds % 60 == 0 => format!("{}m", seconds / 60),
            Some(seconds) => format!("{seconds}s"),
            None => ui::t("Usage window").to_owned(),
        };
        let name = match &window.name {
            Some(name) => format!("{name} · {duration}"),
            None => duration,
        };
        let remaining = (100. - window.used_percent).clamp(0., 100.);
        let reset = window
            .resets_at
            .and_then(|seconds| chrono::DateTime::from_timestamp(seconds, 0))
            .map(|time| {
                time.with_timezone(&chrono::Local)
                    .format("%m/%d %H:%M")
                    .to_string()
            });
        let remaining_label = if remaining > 0. && remaining < 1. {
            "<1%".to_owned()
        } else {
            format!("{}%", remaining.floor())
        };
        v_flex()
            .w_full()
            .gap_1()
            .flex_none()
            .debug_selector({
                let name = name.clone();
                move || format!("quota-window-{name}")
            })
            .child(
                h_flex()
                    .justify_between()
                    .gap_2()
                    .child(Label::new(name).size(LabelSize::Small).truncate())
                    .child(
                        Label::new(format!("{} {remaining_label}", ui::t("Remaining")))
                            .size(LabelSize::Small)
                            .color(if remaining <= 10. {
                                Color::Warning
                            } else {
                                Color::Default
                            }),
                    ),
            )
            .child(
                div()
                    .w_full()
                    .h_1p5()
                    .rounded_full()
                    .bg(cx.theme().colors().border_variant)
                    .child(
                        div()
                            .rounded_full()
                            .h_full()
                            .w(relative(remaining as f32 / 100.))
                            .bg(if remaining <= 10. {
                                cx.theme().status().warning
                            } else {
                                cx.theme().colors().icon_accent
                            }),
                    ),
            )
            .when_some(reset, |panel, time| {
                panel.child(
                    Label::new(format!("{} {time}", ui::t("Resets")))
                        .color(Color::Muted)
                        .size(LabelSize::Small),
                )
            })
    }

    fn render_usage(
        &self,
        content: Stateful<Div>,
        details: &SessionDetails,
        cx: &Context<Self>,
    ) -> Stateful<Div> {
        let thread = self.thread.read(cx);
        let native = self.as_native_thread(cx);
        let native = native.as_ref().map(|native| native.read(cx));
        let model = native.and_then(|thread| thread.model());
        let usage = thread.token_usage();
        let cumulative = native
            .map(|thread| thread.cumulative_token_usage().total_tokens())
            .filter(|tokens| *tokens > 0);
        let used = usage.and_then(|usage| usage.used_tokens);
        let limit = usage
            .and_then(|usage| usage.max_tokens)
            .filter(|limit| *limit > 0)
            .or_else(|| {
                model
                    .map(|model| model.max_token_count())
                    .filter(|limit| *limit > 0)
            });
        let account = details.account.as_ref();
        let quota = if details.loading.is_some() {
            Some(ui::t("Loading…").to_owned())
        } else if !details.quota.is_empty() {
            Some(details.quota.join("\n"))
        } else if !details.can_refresh {
            Some(ui::t("This provider does not report account limits.").to_owned())
        } else if account.is_some_and(|account| account.exhausted) {
            Some(ui::t("Quota exceeded").to_owned())
        } else if account.is_none_or(|account| {
            account.windows.is_empty() && account.credits.is_none() && !account.unlimited_credits
        }) {
            Some(ui::t("Not reported").to_owned())
        } else {
            None
        };
        let token_count = |tokens: u64| ui::utils::format_number_with_commas(tokens.into());
        let summary = match (used, limit) {
            (Some(used), Some(max)) => format!("{} / {}", token_count(used), token_count(max)),
            (Some(used), None) => token_count(used),
            (None, Some(max)) => format!("— / {}", token_count(max)),
            _ => ui::t("Not reported").to_string(),
        };
        content
            .when_some(model, |panel, model| {
                panel.child(
                    h_flex()
                        .gap_1p5()
                        .min_w_0()
                        .child(
                            Icon::new(IconName::AgentUsage)
                                .color(Color::Muted)
                                .size(IconSize::Small),
                        )
                        .child(
                            Label::new(format!("{} · {}", model.provider_name.0, model.name.0))
                                .size(LabelSize::Small)
                                .truncate(),
                        ),
                )
            })
            .child(Self::session_row(ui::t("Context tokens"), summary))
            .when(
                used.is_none() && model.is_some() && !self.has_visible_conversation(cx),
                |panel| {
                    panel.child(
                        Label::new(ui::t("Usage appears after the first response."))
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                    )
                },
            )
            .when_some(cumulative, |panel, total| {
                panel.child(Self::session_row(
                    ui::t("Session tokens"),
                    token_count(total),
                ))
            })
            .when_some(used.zip(limit), |panel, (used, max)| {
                let fraction = (used as f32 / max as f32).clamp(0., 1.);
                panel.child(
                    h_flex()
                        .gap_2()
                        .child(
                            div()
                                .flex_1()
                                .h_1p5()
                                .rounded_full()
                                .bg(cx.theme().colors().border_variant)
                                .child(div().rounded_full().h_full().w(relative(fraction)).bg(
                                    if fraction >= 0.9 {
                                        cx.theme().status().warning
                                    } else {
                                        cx.theme().colors().icon_accent
                                    },
                                )),
                        )
                        .child(
                            Label::new(format!("{:.0}%", fraction * 100.))
                                .size(LabelSize::Small)
                                .color(Color::Muted),
                        ),
                )
            })
            .when_some(
                usage.filter(|usage| usage.input_tokens != 0 || usage.output_tokens != 0),
                |panel, usage| {
                    panel.child(
                        h_flex().w_full().gap_2().flex_wrap().children(
                            [
                                (ui::t("Input tokens"), IconName::ArrowUp, usage.input_tokens),
                                (
                                    ui::t("Output tokens"),
                                    IconName::ArrowDown,
                                    usage.output_tokens,
                                ),
                            ]
                            .into_iter()
                            .map(|(name, icon, tokens)| {
                                v_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .gap_1()
                                    .rounded_lg()
                                    .p_2p5()
                                    .bg(cx.theme().colors().surface_background)
                                    .child(
                                        h_flex()
                                            .gap_1()
                                            .child(
                                                Icon::new(icon)
                                                    .size(IconSize::Small)
                                                    .color(Color::Muted),
                                            )
                                            .child(
                                                Label::new(name)
                                                    .size(LabelSize::Small)
                                                    .color(Color::Muted),
                                            ),
                                    )
                                    .child(
                                        Label::new(token_count(tokens))
                                            .weight(gpui::FontWeight::SEMIBOLD),
                                    )
                            }),
                        ),
                    )
                },
            )
            .when_some(thread.cost(), |panel, cost| {
                panel.child(Self::session_row(
                    ui::t("Cost"),
                    format!("{:.4} {}", cost.amount, cost.currency),
                ))
            })
            .child(
                v_flex()
                    .w_full()
                    .gap_1()
                    .rounded_lg()
                    .p_2p5()
                    .bg(cx.theme().colors().surface_background)
                    .child(
                        Label::new(ui::t("Account quota"))
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                    )
                    .when_some(account, |card, account| {
                        card.gap_2p5()
                            .when_some(account.plan.as_ref(), |card, plan| {
                                card.child(Self::session_row(
                                    ui::t("Subscription plan"),
                                    plan.replace('_', " ").to_uppercase(),
                                ))
                            })
                            .children(
                                account
                                    .windows
                                    .iter()
                                    .map(|window| Self::quota_window(window, cx)),
                            )
                            .when_some(
                                if account.unlimited_credits {
                                    Some(ui::t("Unlimited").to_owned())
                                } else {
                                    account.credits.map(|credits| credits.to_string())
                                },
                                |card, credits| {
                                    card.child(Self::session_row(ui::t("Credits"), credits))
                                },
                            )
                    })
                    .when_some(quota, |card, quota| {
                        card.child(div().text_ui_sm(cx).child(quota))
                    }),
            )
    }

    fn render_resources(
        &self,
        content: Stateful<Div>,
        details: &SessionDetails,
        cx: &Context<Self>,
    ) -> Stateful<Div> {
        let native = self.as_native_thread(cx);
        let capabilities = self.session_capabilities.read();
        let tools = native
            .as_ref()
            .map(|thread| thread.read(cx).available_tool_names(cx));
        let mut area = content;
        if let Some(native) = native {
            let project = native.read(cx).project_context().read(cx);
            let sources = project
                .rules_files()
                .chain(project.memory_file.iter())
                .map(|rule| rule.path_in_worktree.as_unix_str())
                .join(" · ");
            if !sources.is_empty() {
                area = area.child(
                    v_flex()
                        .gap_1()
                        .child(
                            Label::new(ui::t("Instructions"))
                                .color(Color::Muted)
                                .size(LabelSize::Small),
                        )
                        .child(div().text_ui_sm(cx).child(sources)),
                );
            }
            if project.rules_root.is_some() {
                let memory = project.memory_file.as_ref();
                let label = if memory.is_some() {
                    ui::t("Open")
                } else {
                    ui::t("Create")
                };
                let hint = ui::t(
                    "Edit .luma/memory.md. Saved notes are included in future requests for this project.",
                );
                area = area.child(
                    v_flex()
                        .gap_1p5()
                        .p_2p5()
                        .rounded_lg()
                        .bg(cx.theme().colors().surface_background)
                        .child(
                            h_flex()
                                .gap_2()
                                .flex_wrap()
                                .child(Icon::new(IconName::AgentMemory).color(Color::Accent))
                                .child(
                                    Label::new(ui::t("Project memory"))
                                        .weight(gpui::FontWeight::MEDIUM),
                                )
                                .child(div().flex_1())
                                .child(
                                    Button::new("edit-agent-memory", label)
                                        .aria_label(ui::t("Project memory"))
                                        .size(ButtonSize::Medium)
                                        .style(ButtonStyle::OutlinedGhost)
                                        .tab_index(0isize)
                                        .end_icon(
                                            Icon::new(IconName::ArrowUpRight).size(IconSize::Small),
                                        )
                                        .tooltip(Tooltip::text(hint))
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.open_project_memory(window, cx)
                                        })),
                                ),
                        )
                        .child(
                            Label::new(".luma/memory.md")
                                .size(LabelSize::Small)
                                .color(Color::Muted),
                        )
                        .when_some(memory, |card, file| {
                            let line_count = file.text.lines().count();
                            card.child(
                                Label::new(
                                    ui::t("{} lines").replace("{}", &line_count.to_string()),
                                )
                                .color(Color::Muted)
                                .size(LabelSize::Small),
                            )
                        }),
                );
            }
        }
        let skills = capabilities.available_skills();
        area = area.child(
            h_flex()
                .w_full()
                .flex_wrap()
                .gap_1()
                .children(
                    [
                        (
                            "session-skills",
                            ui::t("Skills"),
                            IconName::AgentSkill,
                            "agent.skills",
                        ),
                        (
                            "session-mcp",
                            ui::t("MCP Servers"),
                            IconName::AgentMcp,
                            "context_servers",
                        ),
                        (
                            "session-permissions",
                            ui::t("Tool Permissions"),
                            IconName::AgentShield,
                            "agent.tool_permissions",
                        ),
                    ]
                    .into_iter()
                    .map(|(id, title, icon, path)| {
                        Button::new(id, title)
                            .label_size(LabelSize::Small)
                            .tab_index(0isize)
                            .start_icon(Icon::new(icon).color(Color::Muted).size(IconSize::Small))
                            .on_click(move |_, window, cx| {
                                window.dispatch_action(
                                    Box::new(zed_actions::OpenSettingsAt {
                                        path: path.to_string(),
                                        target: None,
                                    }),
                                    cx,
                                )
                            })
                    }),
                )
                .child(
                    Button::new("session-plugins", ui::t("Extensions"))
                        .label_size(LabelSize::Small)
                        .tab_index(0isize)
                        .start_icon(
                            Icon::new(IconName::AgentPlugin)
                                .color(Color::Muted)
                                .size(IconSize::Small),
                        )
                        .on_click(|_, window, cx| {
                            window.dispatch_action(Box::new(zed_actions::Extensions::default()), cx)
                        }),
                ),
        );
        if !skills.is_empty() {
            area = area.child(
                Button::new(
                    "session-skill-list",
                    format!("{} ({})", ui::t("Session skills"), skills.len()),
                )
                .start_icon(
                    Icon::new(if details.show_skills {
                        IconName::ChevronDown
                    } else {
                        IconName::ChevronRight
                    })
                    .size(IconSize::Small),
                )
                .label_size(LabelSize::Small)
                .aria_expanded(details.show_skills)
                .tab_index(0isize)
                .on_click(cx.listener(|this, _, _, cx| {
                    if let Some(details) = &mut this.details {
                        details.show_skills = !details.show_skills;
                        cx.notify();
                    }
                })),
            );
            if details.show_skills {
                area = area.child(h_flex().flex_wrap().gap_1().children(
                    skills.iter().enumerate().map(|(ix, skill)| {
                        let editor = self.message_editor.clone();
                        let skill = skill.clone();
                        Button::new(("session-skill", ix), skill.name.clone())
                            .tab_index(0isize)
                            .style(ButtonStyle::Filled)
                            .label_size(LabelSize::Small)
                            .disabled(editor.read(cx).editor().read(cx).read_only(cx))
                            .tooltip(Tooltip::text(skill.description.to_string()))
                            .on_click(move |_, window, cx| {
                                if !editor.read(cx).editor().read(cx).read_only(cx) {
                                    editor.focus_handle(cx).focus(window, cx);
                                    editor.update(cx, |editor, cx| {
                                        editor.insert_skill_crease(&skill, window, cx)
                                    });
                                }
                            })
                    }),
                ));
            }
        }
        area.when_some(tools, |panel, tools| {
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
                    .tab_index(0isize)
                    .aria_expanded(details.show_tools)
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
                        div()
                            .text_ui_sm(cx)
                            .text_color(cx.theme().colors().text_muted)
                            .child(tools.iter().join(" · ")),
                    )
                })
        })
    }

    pub(super) fn render_session_details(
        &self,
        side_panel: bool,
        cx: &Context<Self>,
    ) -> Option<AnyElement> {
        let details = self.details.as_ref()?;
        let section = details.section;
        let heading = h_flex()
            .w_full()
            .min_w_0()
            .flex_wrap()
            .gap_1()
            .pb_1p5()
            .children(
                [
                    (
                        SessionSection::Overview,
                        "session-overview",
                        ui::t("Overview"),
                        IconName::AgentActivity,
                    ),
                    (
                        SessionSection::Context,
                        "session-context",
                        ui::t("Context"),
                        IconName::AgentMemory,
                    ),
                    (
                        SessionSection::Usage,
                        "session-usage",
                        ui::t("Usage"),
                        IconName::AgentUsage,
                    ),
                ]
                .into_iter()
                .map(|(target, id, title, icon)| {
                    let active = section == target;
                    div().debug_selector(move || id.to_owned()).child(
                        Button::new(id, title)
                            .size(ButtonSize::Medium)
                            .tab_index(0isize)
                            .label_size(LabelSize::Small)
                            .toggle_state(active)
                            .selected_style(ButtonStyle::Filled)
                            .color(if active { Color::Default } else { Color::Muted })
                            .start_icon(Icon::new(icon).size(IconSize::Small).color(if active {
                                Color::Accent
                            } else {
                                Color::Muted
                            }))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if let Some(details) = &mut this.details {
                                    let changed = details.section != target;
                                    details.section = target;
                                    if changed && target == SessionSection::Usage {
                                        this.refresh_quota(cx);
                                    }
                                    cx.notify();
                                }
                            })),
                    )
                }),
            )
            .child(div().flex_1())
            .when(
                section == SessionSection::Usage
                    && details.can_refresh
                    && details.loading.is_none(),
                |row| {
                    row.child(
                        IconButton::new("reload-quota", IconName::RotateCw)
                            .icon_size(IconSize::Small)
                            .tab_index(0isize)
                            .aria_label(ui::t("Refresh quota"))
                            .tooltip(Tooltip::text(ui::t("Refresh quota")))
                            .on_click(cx.listener(|this, _, _, cx| this.refresh_quota(cx))),
                    )
                },
            )
            .child(
                IconButton::new("close-details", IconName::Close)
                    .icon_size(IconSize::Small)
                    .tab_index(0isize)
                    .aria_label(ui::t("Close"))
                    .tooltip(Tooltip::text(ui::t("Close")))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.toggle_details(cx);
                        this.message_editor.focus_handle(cx).focus(window, cx);
                    })),
            );

        let content = v_flex()
            .id(("session-section", section as usize))
            .w_full()
            .min_h_0()
            .gap_2()
            .px_1()
            .py_1()
            .overflow_y_scroll();
        let content = match section {
            SessionSection::Overview => self.render_overview(content, cx),
            SessionSection::Context => self.render_resources(content, details, cx),
            SessionSection::Usage => self.render_usage(content, details, cx),
        };
        Some(
            v_flex()
                .id("session-details")
                .debug_selector(|| "session-details".into())
                .min_h_0()
                .when(side_panel, |panel| {
                    panel
                        .debug_selector(|| "session-details-side".into())
                        .flex_none()
                        .w(px(348.))
                        .mr_2()
                        .my_2()
                })
                .when(!side_panel, |panel| {
                    panel
                        .mx_2()
                        .max_h(relative(0.42))
                        .when(self.in_agent_workspace(cx), |panel| panel.mx_5())
                })
                .rounded_xl()
                .border_1()
                .border_color(cx.theme().colors().border_variant)
                .bg(cx.theme().colors().elevated_surface_background)
                .p_2()
                .child(heading)
                .child(content)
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
