use super::*;
mod code_tools;
mod operations;
mod overview;
mod permissions;
mod usage;

#[derive(Clone)]
enum ProjectAccess {
    Native(agent_servers::SessionTools),
    Acp(agent_servers::AcpIdeTools),
}

impl ProjectAccess {
    fn verify(&self, cx: &mut App) -> Result<()> {
        match self {
            Self::Native(tools) => tools.verify(cx),
            Self::Acp(tools) => tools.verify(cx),
        }
    }
    fn toggle(&self, cx: &mut App) -> Result<()> {
        match self {
            Self::Native(tools) => tools.toggle(cx),
            Self::Acp(tools) => tools.toggle(cx),
        }
    }
}

pub(super) struct ResizeDetails;

#[derive(Default, PartialEq, Eq, Clone, Copy)]
enum SessionSection {
    #[default]
    Overview,
    Context,
    Usage,
    Changes,
}

#[derive(Clone, Copy)]
enum ResourceGroup {
    Skills,
    Commands,
    Tools,
}

#[derive(Default)]
pub(super) struct SessionDetails {
    operations: operations::Operations,
    quota: Vec<String>,
    pub(super) account: Option<language_model::AccountQuota>,
    quota_source: Option<QuotaSource>,
    _provider_subscription: Option<Subscription>,
    loading: Option<Task<()>>,
    auth_observer: Option<Task<()>>,
    can_refresh: bool,
    scroll: ScrollHandle,
    search: Option<Entity<Editor>>,
    _search_watch: Option<Subscription>,
    show_breakdown: bool,
    ide_checked: Option<bool>,
    show_used: bool,
    show_sources: bool,
    show_commands: bool,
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

struct PermissionChoice {
    selector: &'static str,
    title: &'static str,
    hint: &'static str,
    icon: IconName,
    warning: bool,
}

impl PermissionChoice {
    fn agent(full: bool, disabled: bool) -> Self {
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
        Self {
            selector: if full {
                "access-full"
            } else {
                "access-default"
            },
            title,
            hint,
            icon,
            warning: full,
        }
    }

    fn row(&self, selected: bool, disabled: bool, width: Pixels, cx: &App) -> AnyElement {
        let selector = self.selector;
        let color = if disabled {
            Color::Disabled
        } else if self.warning {
            Color::Warning
        } else {
            Color::Default
        };
        h_flex()
            .debug_selector(move || selector.into())
            .w(width)
            .min_w_0()
            .py_1p5()
            .gap_2()
            .items_start()
            .child(
                div()
                    .pt_0p5()
                    .child(Icon::new(self.icon).color(color).size(IconSize::Medium)),
            )
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_0p5()
                    .child(
                        Label::new(self.title)
                            .weight(gpui::FontWeight::MEDIUM)
                            .color(color),
                    )
                    .child(
                        div()
                            .text_ui_sm(cx)
                            .text_color(cx.theme().colors().text_muted)
                            .child(self.hint),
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

    fn picker(self, compact: bool) -> PopoverMenu<ContextMenu> {
        let color = if self.warning {
            Color::Warning
        } else {
            Color::Muted
        };
        let trigger = Button::new("thread-full-access", if compact { "" } else { self.title })
            .label_size(LabelSize::Small)
            .size(ButtonSize::Medium)
            .start_icon(Icon::new(self.icon).size(IconSize::Medium).color(color))
            .when(!compact, |button| {
                button.end_icon(
                    Icon::new(IconName::ChevronDown)
                        .size(IconSize::XSmall)
                        .color(color),
                )
            })
            .color(color)
            .when(self.warning, |button| {
                button.style(ButtonStyle::Tinted(TintColor::Warning))
            })
            .aria_label(self.title)
            .aria_description(ui::t("Permissions for this thread"))
            .tab_index(0isize);
        PopoverMenu::new("thread-permissions-menu")
            .trigger_with_tooltip(
                trigger,
                Tooltip::text(format!(
                    "{} · {}",
                    ui::t("Permissions for this thread"),
                    self.title
                )),
            )
            .anchor(gpui::Anchor::BottomLeft)
            .offset(gpui::point(px(0.), px(-5.)))
    }
}

impl ThreadView {
    pub(super) fn render_full_access_control(
        &self,
        compact: bool,
        cx: &Context<Self>,
    ) -> Option<AnyElement> {
        let picker = if let Some(provider) = agent_servers::NativeProvider::from_id(&self.agent_id)
        {
            self.runtime_permission_picker(provider, compact, cx)
        } else {
            let native = self.as_native_thread(cx)?;
            let enabled = native.read(cx).full_access_enabled(cx);
            let owner = cx.weak_entity();
            let thread_id = native.entity_id();
            PermissionChoice::agent(enabled, false)
                .picker(compact)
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
                                        PermissionChoice::agent(full, disabled)
                                            .row(selected, disabled, width, cx)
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
                                                    && thread.read(cx).full_access_enabled(cx)
                                                        != full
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
                })
        };
        Some(
            div()
                .debug_selector(|| "composer-permissions".into())
                .child(picker.with_handle(self.permission_dropdown_handle.clone()))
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

    pub(super) fn open_session_usage(&mut self, cx: &mut Context<Self>) {
        if self.details.is_none() {
            self.toggle_details(cx);
        }
        self.select_session_section(SessionSection::Usage, cx);
    }

    fn select_session_section(&mut self, target: SessionSection, cx: &mut Context<Self>) {
        if let Some(details) = &mut self.details
            && details.section != target
        {
            details.section = target;
            details.scroll.set_offset(Default::default());
            if target == SessionSection::Usage {
                self.refresh_quota(cx);
            }
            cx.notify();
        }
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
            let mut account = None;
            let quota = match request.await {
                Ok(status) => {
                    if !status.windows.is_empty() {
                        account = Some(language_model::AccountQuota {
                            windows: status.windows,
                            ..Default::default()
                        });
                    }
                    status.lines
                }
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
                    details.account = account;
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
        let native = agent_servers::SessionTools::for_thread(&self.thread, cx);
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
                        _ => {
                            tool_summary::tool_summary(tool, cx)
                                .or_else(|| {
                                    native.as_ref()?.facts.with(|facts| {
                                        let fact = facts.tool(tool.id.0.as_ref())?;
                                        if !fact.changes.is_empty() {
                                            return Some(ui::t("Review {count} files").replace(
                                                "{count}",
                                                &fact.changes.len().to_string(),
                                            ));
                                        }
                                        let path = Path::new(fact.read_path.as_deref()?);
                                        let name = path.file_name()?.to_str()?;
                                        (!name.chars().any(char::is_control) && name.len() <= 256)
                                            .then(|| format!("{} · {name}", ui::t("Read file")))
                                    })
                                })
                                .unwrap_or_else(|| ui::t("Tool call").to_string())
                        }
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
            .min_w_0()
            .min_h_7()
            .px_1p5()
            .flex_none()
            .gap_2()
            .justify_between()
            .child(Label::new(title).size(LabelSize::Small).color(Color::Muted))
            .child(
                div()
                    .min_w_0()
                    .child(Label::new(value).size(LabelSize::Small).truncate()),
            )
    }

    fn labeled_session_row(id: &'static str, title: &'static str, value: String) -> Stateful<Div> {
        let label = format!("{title} · {value}");
        Self::session_row(title, value)
            .id(id)
            .role(gpui::Role::Label)
            .aria_label(label.clone())
            .tooltip(Tooltip::text(label))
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

    fn section_heading(label: &'static str, cx: &App) -> Div {
        h_flex()
            .w_full()
            .flex_none()
            .mt_4()
            .px(DynamicSpacing::Base04.rems(cx))
            .mb_1()
            .child(
                Label::new(label)
                    .size(LabelSize::Small)
                    .weight(gpui::FontWeight::MEDIUM)
                    .color(Color::Muted),
            )
    }

    fn detail_action(
        id: impl Into<gpui::ElementId>,
        icon: IconName,
        title: impl Into<SharedString>,
        detail: impl Into<SharedString>,
        trailing: IconName,
    ) -> ButtonLike {
        let title = title.into();
        let detail = detail.into();
        ButtonLike::new(id)
            .height(rems_from_px(33_f32).into())
            .full_width()
            .tab_index(0isize)
            .aria_label(title.clone())
            .when(!detail.is_empty(), |button| {
                button.aria_description(detail.clone())
            })
            .child(
                h_flex()
                    .w_full()
                    .min_w_0()
                    .gap_2()
                    .group("session-row")
                    .text_left()
                    .child(Icon::new(icon).size(IconSize::Medium).color(Color::Muted))
                    .child(div().flex_1().min_w_0().child(Label::new(title).truncate()))
                    .when(!detail.is_empty(), |row| {
                        row.child(
                            div().min_w_0().max_w(relative(0.44)).child(
                                Label::new(detail.clone())
                                    .size(LabelSize::Small)
                                    .color(Color::Muted)
                                    .truncate(),
                            ),
                        )
                    })
                    .child(
                        div()
                            .flex_none()
                            .when(
                                !matches!(trailing, IconName::ChevronDown | IconName::ChevronRight)
                                    || detail.starts_with('/'),
                                |slot| {
                                    slot.opacity(0.)
                                        .group_hover("session-row", |style| style.opacity(1.))
                                },
                            )
                            .child(
                                Icon::new(trailing)
                                    .size(IconSize::XSmall)
                                    .color(Color::Muted),
                            ),
                    ),
            )
    }

    fn session_identity(&self, cx: &App) -> Div {
        let thread = self.thread.read(cx);
        let connection = thread.connection();
        let native = self.as_native_thread(cx);
        let model = native.as_ref().and_then(|thread| thread.read(cx).model());
        let name = model
            .map(|model| model.name.0.to_string())
            .or_else(|| {
                self.config_options_view.as_ref().and_then(|config| {
                    config
                        .read(cx)
                        .selected_label(acp_v2::SessionConfigOptionCategory::Model)
                })
            })
            .or_else(|| self.current_model_id(cx))
            .unwrap_or_else(|| ui::t("Not selected").to_owned());
        let runtime = agent_servers::NativeProvider::from_id(&self.agent_id);
        let provider = model
            .map(|model| model.provider_name.0.to_string())
            .or_else(|| {
                (native.is_none() && runtime.is_none()).then(|| {
                    match connection.protocol_version() {
                        Some(ProtocolVersion::V1) => "ACP v1",
                        Some(ProtocolVersion::V2) => "ACP v2",
                        _ => "ACP",
                    }
                    .to_owned()
                })
            });
        let label =
            provider.map_or_else(|| name.clone(), |provider| format!("{provider} · {name}"));
        let logo = self
            .agent_icon_from_external_svg
            .clone()
            .map(Icon::from_external_svg)
            .unwrap_or_else(|| Icon::new(self.agent_icon));
        h_flex()
            .flex_none()
            .min_w_0()
            .px_1p5()
            .py_2()
            .gap_2p5()
            .child(
                logo.size(IconSize::Custom(rems_from_px(22_f32)))
                    .color(Color::Default),
            )
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_0p5()
                    .child(
                        Label::new(self.agent_display_name.clone())
                            .weight(gpui::FontWeight::SEMIBOLD)
                            .truncate(),
                    )
                    .child(
                        div()
                            .id("session-model-name")
                            .tooltip(Tooltip::text(label.clone()))
                            .child(
                                Label::new(label)
                                    .size(LabelSize::Small)
                                    .color(Color::Muted)
                                    .truncate(),
                            ),
                    ),
            )
            .when_some(
                connection.runtime_summary(thread.session_id()),
                |row, summary| {
                    row.child(
                        IconButton::new("native-settings", IconName::Settings)
                            .icon_size(IconSize::Small)
                            .icon_color(Color::Muted)
                            .aria_label(ui::t("Native runtimes"))
                            .tab_index(0isize)
                            .tooltip(Tooltip::text(summary))
                            .on_click(|_, window, cx| {
                                window.dispatch_action(
                                    Box::new(zed_actions::OpenSettingsAt {
                                        path: "native_runtimes".to_owned(),
                                        target: None,
                                    }),
                                    cx,
                                )
                            }),
                    )
                },
            )
            .when_some(connection.agent_version(), |row, version| {
                row.child(
                    Label::new(version.to_string())
                        .color(Color::Muted)
                        .size(LabelSize::Small)
                        .truncate(),
                )
            })
    }

    fn toggle_resource_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(details) = &mut self.details else {
            return;
        };
        if details.search.take().is_some() {
            details._search_watch = None;
            self.message_editor.focus_handle(cx).focus(window, cx);
        } else {
            let editor = cx.new(|cx| {
                let mut editor = Editor::single_line(window, cx);
                editor.set_placeholder_text(
                    ui::t("Search skills, commands and tools…"),
                    window,
                    cx,
                );
                editor
            });
            details._search_watch =
                Some(cx.subscribe(&editor, |this, _, event: &EditorEvent, cx| {
                    if matches!(event, EditorEvent::BufferEdited)
                        && let Some(details) = &this.details
                    {
                        details.scroll.set_offset(Default::default());
                        cx.notify();
                    }
                }));
            editor.focus_handle(cx).focus(window, cx);
            details.search = Some(editor);
        }
        details.scroll.set_offset(Default::default());
        cx.notify();
    }

    fn resource_search_field(
        &self,
        search: &Entity<Editor>,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let search = search.clone();
        let focus = search.focus_handle(cx);
        h_flex()
            .id("session-filter")
            .debug_selector(|| "session-filter".into())
            .flex_none()
            .gap_1p5()
            .h_8()
            .mx_3()
            .mt_2()
            .pl_2()
            .pr_1()
            .rounded_md()
            .bg(cx.theme().colors().element_background.opacity(0.65))
            .on_mouse_down(gpui::MouseButton::Left, move |_, window, cx| {
                focus.focus(window, cx)
            })
            .on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, window, cx| {
                if event.keystroke.key == "escape" {
                    this.toggle_resource_search(window, cx);
                    window.prevent_default();
                    cx.stop_propagation();
                }
            }))
            .child(
                Icon::new(IconName::MagnifyingGlass)
                    .size(IconSize::Small)
                    .color(Color::Muted),
            )
            .child(div().flex_1().min_w_0().child(search.clone()))
            .child(
                div()
                    .debug_selector(|| "resource-search-clear".into())
                    .child(
                        IconButton::new("resource-search-clear", IconName::Close)
                            .icon_size(IconSize::XSmall)
                            .tab_index(0isize)
                            .aria_label(ui::t("Clear Search"))
                            .tooltip(Tooltip::text(ui::t("Clear Search")))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                if search.read(cx).text(cx).is_empty() {
                                    this.toggle_resource_search(window, cx)
                                } else {
                                    search.update(cx, |editor, cx| editor.set_text("", window, cx));
                                    search.focus_handle(cx).focus(window, cx);
                                }
                            })),
                    ),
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
        let query = details
            .search
            .as_ref()
            .map(|editor| editor.read(cx).text(cx).trim().to_lowercase())
            .unwrap_or_default();
        let searching = !query.is_empty();
        let matches = |value: &str| !searching || value.to_lowercase().contains(&query);
        let mut area = content;
        if !searching && let Some(native) = native.as_ref() {
            let project = native.read(cx).project_context().read(cx);
            let mut sources = project.rules_files().peekable();
            if sources.peek().is_some() {
                area = area.child(Self::section_heading(ui::t("Instructions"), cx));
                for (index, file) in sources.enumerate() {
                    let entry = ProjectEntryId::from_usize(file.project_entry_id);
                    let path = file.path_in_worktree.as_unix_str().to_owned();
                    let workspace = self.workspace.clone();
                    area = area.child(
                        Self::detail_action(
                            ("source", index),
                            IconName::FileTextOutlined,
                            path.clone(),
                            "",
                            IconName::ArrowUpRight,
                        )
                        .tooltip(Tooltip::text(path))
                        .on_click(move |_, window, cx| {
                            if let Some(workspace) = workspace.upgrade() {
                                workspace.update(cx, |workspace, cx| {
                                    let path =
                                        workspace.project().read(cx).path_for_entry(entry, cx);
                                    if let Some(path) = path {
                                        workspace
                                            .open_path(path, None, true, window, cx)
                                            .detach_and_log_err(cx);
                                    } else {
                                        workspace
                                            .show_error(anyhow!("{}", ui::t("File not found")), cx);
                                    }
                                });
                            }
                        }),
                    );
                }
            }
            if project.rules_root.is_some() {
                let detail = project.memory_file.as_ref().map_or_else(
                    || ui::t("Create").to_owned(),
                    |memory| {
                        ui::t("{} lines").replace("{}", &memory.text.lines().count().to_string())
                    },
                );
                area=area.child(Self::section_heading(ui::t("Project memory"), cx))
                    .child(Self::detail_action("edit-agent-memory",IconName::AgentMemory,".luma/memory.md",detail,IconName::ArrowUpRight)
                        .aria_label(ui::t("Project memory"))
                        .tooltip(Tooltip::text(ui::t("Edit .luma/memory.md. Saved notes are included in future requests for this project.")))
                        .on_click(cx.listener(|this,_,window,cx|this.open_project_memory(window,cx))));
            }
        }
        let skills = capabilities.available_skills();
        let commands = capabilities.available_commands();
        let mut tools = native
            .as_ref()
            .map(|thread| thread.read(cx).available_tool_names(cx))
            .unwrap_or_default();
        tools.sort_unstable();
        let mut found = false;
        let search_skills = skills
            .iter()
            .enumerate()
            .filter(|(_, skill)| {
                matches(&skill.name) || matches(&skill.description) || matches(&skill.source)
            })
            .collect::<Vec<_>>();
        let search_commands = commands
            .iter()
            .enumerate()
            .filter(|(_, command)| matches(command.name()) || matches(command.description()))
            .collect::<Vec<_>>();
        tools.retain(|name| matches(name));
        let read_only = self.message_editor.read(cx).editor().read(cx).read_only(cx);
        if !search_skills.is_empty() {
            found = true;
            area = area.child(self.resource_group(
                ResourceGroup::Skills,
                search_skills.len(),
                details,
                searching,
                cx,
            ));
            if searching || details.show_skills {
                area = area.children(search_skills.into_iter().map(|(index, skill)| {
                    let editor = self.message_editor.clone();
                    let skill = skill.clone();
                    let detail = if skill.source.is_empty() {
                        ui::t("Global").into()
                    } else {
                        skill.source.clone()
                    };
                    Self::detail_action(
                        ("session-skill", index),
                        IconName::AgentSkill,
                        skill.name.to_string(),
                        detail,
                        IconName::Plus,
                    )
                    .disabled(read_only)
                    .tooltip(Tooltip::text(skill.description.to_string()))
                    .on_click(move |_, window, cx| {
                        if !editor.read(cx).editor().read(cx).read_only(cx) {
                            editor.focus_handle(cx).focus(window, cx);
                            editor.update(cx, |editor, cx| {
                                editor.insert_skill_crease(&skill, window, cx)
                            });
                        }
                    })
                }));
            }
        }
        if !search_commands.is_empty() {
            found = true;
            area = area.child(self.resource_group(
                ResourceGroup::Commands,
                search_commands.len(),
                details,
                searching,
                cx,
            ));
            if searching || details.show_commands {
                area = area.children(search_commands.into_iter().map(|(index, command)| {
                    let text = format!("/{}", command.name());
                    let editor = self.message_editor.clone();
                    Self::detail_action(
                        ("session-command", index),
                        IconName::Command,
                        text.clone(),
                        command
                            .description()
                            .lines()
                            .next()
                            .unwrap_or_default()
                            .trim()
                            .to_owned(),
                        IconName::Plus,
                    )
                    .disabled(read_only)
                    .tooltip(Tooltip::text(command.description().to_owned()))
                    .on_click(move |_, window, cx| {
                        if !editor.read(cx).editor().read(cx).read_only(cx) {
                            editor.update(cx, |editor, cx| {
                                editor.set_cursor_offset(0, window, cx);
                                editor.insert_text(&format!("{text} "), window, cx)
                            });
                            editor.focus_handle(cx).focus(window, cx);
                        }
                    })
                }));
            }
        }
        if !tools.is_empty() {
            found = true;
            area = area.child(self.resource_group(
                ResourceGroup::Tools,
                tools.len(),
                details,
                searching,
                cx,
            ));
            if searching || details.show_tools {
                area = area.children(tools.into_iter().enumerate().map(|(index, name)| {
                    let icon = match name.as_ref() {
                        "browser" | "fetch" => IconName::ToolWeb,
                        "edit_file" | "write_file" | "apply_code_action" | "rename_symbol" => {
                            IconName::ToolPencil
                        }
                        "database" => IconName::Database,
                        "diagnostics" | "get_code_actions" => IconName::ToolDiagnostics,
                        "terminal" => IconName::ToolTerminal,
                        "ssh" => IconName::Server,
                        "delete_path" => IconName::ToolDeleteFile,
                        "read_file" | "copy_path" | "move_path" => IconName::File,
                        "list_directory" | "create_directory" => IconName::Folder,
                        "grep" | "find_path" | "find_references" | "java_context"
                        | "go_to_definition" => IconName::ToolSearch,
                        "spawn_agent" | "create_thread" | "list_agents_and_models" => {
                            IconName::Thread
                        }
                        "skill" => IconName::AgentSkill,
                        _ => IconName::AgentMcp,
                    };
                    let hint = format!("{} · {name}", ui::t("Copy tool name"));
                    div()
                        .w_full()
                        .flex_none()
                        .debug_selector({
                            let name = name.clone();
                            move || format!("session-tool-name-{name}")
                        })
                        .child(
                            Self::detail_action(
                                ("session-tool-name", index),
                                icon,
                                name.clone(),
                                "",
                                IconName::Copy,
                            )
                            .aria_description(ui::t("Copy tool name"))
                            .tooltip(Tooltip::text(hint))
                            .on_click(cx.listener(
                                move |this, _, _, cx| {
                                    cx.write_to_clipboard(ClipboardItem::new_string(
                                        name.to_string(),
                                    ));
                                    this.show_local_command_toast(ui::t("Tool name copied"), cx);
                                },
                            )),
                        )
                }));
            }
        }
        if let Some(catalog) = agent_servers::NativeCatalog::for_thread(&self.thread, cx)
            && let Some((agents_title, agents, skills, plugins, mcp)) = catalog
                .claude
                .as_ref()
                .map(|info| {
                    (
                        ui::t("Subagents"),
                        info.agents.clone(),
                        &info.skills,
                        &info.plugins,
                        &info.mcp,
                    )
                })
                .or_else(|| {
                    let info = catalog.open_code.as_ref()?;
                    let agents = info
                        .agents
                        .iter()
                        .map(|agent| {
                            if agent.name == agent.id {
                                agent.name.clone()
                            } else {
                                format!("{} · {}", agent.name, agent.id)
                            }
                        })
                        .collect();
                    Some((
                        ui::t("Agents"),
                        agents,
                        &info.skills,
                        &info.plugins,
                        &info.mcp,
                    ))
                })
        {
            let servers = mcp
                .iter()
                .map(|server| {
                    let status = match server.status.as_str() {
                        "connected" => ui::t("Connected"),
                        "failed" => ui::t("Failed"),
                        "needs-auth" | "needs_auth" => ui::t("Authentication Required"),
                        "pending" => ui::t("Pending"),
                        "disabled" => ui::t("Disabled"),
                        _ => server.status.as_str(),
                    };
                    format!("{} · {status}", server.name)
                })
                .collect::<Vec<_>>();
            for (id, title, names) in [
                ("native-agents", agents_title, &agents),
                ("native-skills", ui::t("Skills"), skills),
                ("native-plugins", ui::t("Plugins"), plugins),
                ("native-mcp", ui::t("MCP Servers"), &servers),
            ] {
                let mut results = names
                    .iter()
                    .filter(|name| matches(name) || matches(title))
                    .peekable();
                if results.peek().is_none() {
                    continue;
                }
                found = true;
                area = area.child(
                    v_flex()
                        .id(id)
                        .min_w_0()
                        .flex_none()
                        .role(gpui::Role::Group)
                        .aria_label(title)
                        .child(Self::section_heading(title, cx))
                        .children(results.enumerate().map(|(index, name)| {
                            div()
                                .id(("native-resource", index))
                                .px_1p5()
                                .py_0p5()
                                .min_w_0()
                                .role(gpui::Role::Label)
                                .aria_label(name.clone())
                                .tooltip(Tooltip::text(name.clone()))
                                .child(
                                    Label::new(name.clone())
                                        .size(LabelSize::Small)
                                        .truncate_middle(),
                                )
                        })),
                );
            }
        }
        if searching {
            return area.when(!found, |panel| {
                panel.child(
                    div()
                        .debug_selector(|| "session-no-matches".into())
                        .p_3()
                        .child(
                            Label::new(ui::t("No matching resources"))
                                .color(Color::Muted)
                                .size(LabelSize::Small),
                        ),
                )
            });
        }
        // Luma tool policies do not configure a provider's own harness.
        if let Some(provider) = agent_servers::NativeProvider::from_id(&self.agent_id) {
            return area
                .when(!found, |area| {
                    area.child(
                        div().px_1p5().py_2().child(
                            Label::new(ui::t("No commands or skills reported."))
                                .size(LabelSize::Small)
                                .color(Color::Muted),
                        ),
                    )
                })
                .child(Self::section_heading(ui::t("Runtime settings"), cx))
                .child(
                    Self::detail_action(
                        "native-runtime-settings",
                        self.agent_icon,
                        provider.label(),
                        "",
                        IconName::ArrowUpRight,
                    )
                    .on_click(|_, window, cx| {
                        window.dispatch_action(
                            Box::new(zed_actions::OpenSettingsAt {
                                path: "native_runtimes".into(),
                                target: None,
                            }),
                            cx,
                        )
                    }),
                );
        }
        area.child(Self::section_heading(ui::t("Session configuration"), cx))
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
                    Self::detail_action(id, icon, title, "", IconName::ArrowUpRight).on_click(
                        move |_, window, cx| {
                            window.dispatch_action(
                                Box::new(zed_actions::OpenSettingsAt {
                                    path: path.to_string(),
                                    target: None,
                                }),
                                cx,
                            )
                        },
                    )
                }),
            )
            .child(
                Self::detail_action(
                    "session-plugins",
                    IconName::AgentPlugin,
                    ui::t("Extensions"),
                    "",
                    IconName::ArrowUpRight,
                )
                .on_click(|_, window, cx| {
                    window.dispatch_action(Box::new(zed_actions::Extensions::default()), cx)
                }),
            )
    }

    fn resource_group(
        &self,
        group: ResourceGroup,
        count: usize,
        details: &SessionDetails,
        searching: bool,
        cx: &Context<Self>,
    ) -> Div {
        let (id, title, open) = match group {
            ResourceGroup::Skills => (
                "session-skill-list",
                ui::t("Session skills"),
                details.show_skills,
            ),
            ResourceGroup::Commands => (
                "session-command-list",
                ui::t("Session commands"),
                details.show_commands,
            ),
            ResourceGroup::Tools => (
                "available-tools",
                ui::t("Available Tools"),
                details.show_tools,
            ),
        };
        let icon = match group {
            ResourceGroup::Skills => IconName::AgentSkill,
            ResourceGroup::Commands => IconName::Command,
            ResourceGroup::Tools => IconName::AgentMcp,
        };
        let expanded = searching || open;
        let chevron = div()
            .flex_none()
            .debug_selector(move || format!("{id}-chevron"))
            .child(
                Icon::new(if expanded {
                    IconName::ChevronDown
                } else {
                    IconName::ChevronRight
                })
                .size(IconSize::XSmall)
                .color(Color::Muted),
            );
        let label = h_flex()
            .gap_1p5()
            .w_full()
            .min_w_0()
            .child(
                div()
                    .min_w_0()
                    .debug_selector(move || format!("{id}-label"))
                    .child(
                        h_flex()
                            .gap_2()
                            .child(Icon::new(icon).size(IconSize::Medium).color(Color::Muted))
                            .child(
                                Label::new(title)
                                    .weight(gpui::FontWeight::MEDIUM)
                                    .truncate(),
                            ),
                    ),
            )
            .child(
                div()
                    .px_1p5()
                    .rounded_md()
                    .bg(cx.theme().colors().element_background.opacity(0.7))
                    .child(
                        Label::new(count.to_string())
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                    ),
            )
            .when(!searching, |row| {
                row.child(div().flex_1().min_w_0()).child(chevron)
            });
        div()
            .w_full()
            .mt_2()
            .flex_none()
            .debug_selector(|| id.into())
            .map(|row| {
                if searching {
                    row.px(DynamicSpacing::Base04.rems(cx)).py_1().child(label)
                } else {
                    row.child(
                        ButtonLike::new(id)
                            .height(ButtonSize::Medium.rems().into())
                            .full_width()
                            .tab_index(0isize)
                            .aria_label(format!("{title} ({count})"))
                            .aria_expanded(expanded)
                            .child(label)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if let Some(state) = &mut this.details {
                                    let enabled = match group {
                                        ResourceGroup::Skills => &mut state.show_skills,
                                        ResourceGroup::Commands => &mut state.show_commands,
                                        ResourceGroup::Tools => &mut state.show_tools,
                                    };
                                    *enabled = !*enabled;
                                    cx.notify();
                                }
                            })),
                    )
                }
            })
    }

    fn bounded_session_width(available: Pixels, desired: Pixels, rem: Pixels) -> Pixels {
        desired.clamp(rem * 19., available * 0.5).round()
    }

    pub(crate) fn session_width(&self, available: Pixels, window: &Window) -> Option<Pixels> {
        self.details.as_ref()?;
        // The workspace can also contain an editor. Both headers and content
        // must use the conversation bounds, never the viewport width.
        if available < window.rem_size() * 53. {
            return None;
        }
        let desired = self
            .details_fraction
            .map_or(window.rem_size() * 22., |ratio| available * ratio);
        Some(Self::bounded_session_width(
            available,
            desired,
            window.rem_size(),
        ))
    }

    pub(crate) fn resize_details(
        &mut self,
        available: Pixels,
        desired: Pixels,
        rem: Pixels,
        cx: &mut Context<Self>,
    ) {
        if self.details.is_some() && available >= rem * 53. {
            self.details_fraction =
                Some(Self::bounded_session_width(available, desired, rem) / available);
            cx.notify();
        }
    }

    fn details_splitter(&self, cx: &Context<Self>) -> impl IntoElement + use<> {
        let accent = cx.theme().colors().icon_accent;
        gpui::deferred(
            div()
                .id("session-details-splitter")
                .debug_selector(|| "session-details-splitter".into())
                .absolute()
                .top_0()
                .left(px(-5.))
                .w(px(9.))
                .h_full()
                .occlude()
                .cursor_col_resize()
                .group("details-divider")
                .flex()
                .justify_center()
                .child(
                    div()
                        .w_px()
                        .h_full()
                        .group_hover("details-divider", move |line| line.bg(accent))
                        .drag_over::<ResizeDetails>(move |style, _, _, _| style.bg(accent)),
                )
                .on_drag(ResizeDetails, |_, _, _, cx| {
                    cx.stop_propagation();
                    cx.new(|_| gpui::Empty)
                })
                .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_mouse_up(
                    gpui::MouseButton::Left,
                    cx.listener(|this, event: &gpui::MouseUpEvent, _, cx| {
                        if event.click_count == 2 {
                            this.details_fraction = None;
                            cx.notify();
                        }
                        cx.stop_propagation();
                    }),
                ),
        )
    }

    #[cfg(feature = "test-support")]
    pub fn details_visible(&self) -> bool {
        self.details.is_some()
    }

    pub(crate) fn render_details_toggle(&self, cx: &Context<Self>) -> impl IntoElement + use<> {
        let open = self.details.is_some();
        let label = if open {
            ui::t("Hide session details")
        } else {
            ui::t("Show session details")
        };
        div()
            .debug_selector(|| "session-details-toggle".into())
            .flex_none()
            .child(
                div()
                    .when(open, |slot| slot.debug_selector(|| "session-close".into()))
                    .child(
                        IconButton::new("session-details-toggle", IconName::AgentDetails)
                            .icon_size(IconSize::Medium)
                            .icon_color(Color::Muted)
                            .size(ButtonSize::Medium)
                            .width(rems_from_px(28_f32))
                            .tab_index(0isize)
                            .aria_label(label)
                            .aria_expanded(open)
                            .toggle_state(open)
                            .selected_style(ButtonStyle::Filled)
                            .selected_icon_color(Color::Default)
                            .tooltip(Tooltip::text(label))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.toggle_details(cx);
                                if this.details.is_none() {
                                    this.message_editor.focus_handle(cx).focus(window, cx);
                                }
                            })),
                    ),
            )
    }

    fn session_segment(
        id: &'static str,
        title: &'static str,
        active: bool,
        cx: &App,
        on_click: impl Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Div {
        div()
            .debug_selector(move || id.into())
            .flex_1()
            .min_w_0()
            .when(active, |slot| {
                slot.rounded_md()
                    .bg(cx.theme().colors().elevated_surface_background)
                    .shadow_sm()
            })
            .child(
                ButtonLike::new(id)
                    .full_width()
                    .height(rems_from_px(25_f32).into())
                    .aria_label(title)
                    .tooltip(Tooltip::text(match id {
                        "session-context" => ui::t("Tools and connections"),
                        "session-checks" => ui::t("Changes and checks"),
                        _ => title,
                    }))
                    .tab_index(0isize)
                    .toggle_state(active)
                    .selected_style(ButtonStyle::Transparent)
                    .child(
                        h_flex().w_full().min_w_0().justify_center().child(
                            Label::new(title)
                                .size(LabelSize::Small)
                                .truncate()
                                .weight(if active {
                                    gpui::FontWeight::SEMIBOLD
                                } else {
                                    gpui::FontWeight::MEDIUM
                                })
                                .color(if active { Color::Default } else { Color::Muted }),
                        ),
                    )
                    .on_click(on_click),
            )
    }

    pub(crate) fn render_session_tabs(&self, cx: &Context<Self>) -> Option<AnyElement> {
        let details = self.details.as_ref()?;
        let section = details.section;
        let colors = cx.theme().colors();
        let tabs = h_flex()
            .flex_1()
            .min_w_0()
            .gap_0p5()
            .p_0p5()
            .rounded_lg()
            .bg(colors.element_background.opacity(0.7))
            .children(
                [
                    (
                        SessionSection::Overview,
                        "session-overview",
                        ui::t("Context"),
                    ),
                    (SessionSection::Usage, "session-usage", ui::t("Usage")),
                    (SessionSection::Context, "session-context", ui::t("Tools")),
                    (SessionSection::Changes, "session-checks", ui::t("Changes")),
                ]
                .into_iter()
                .map(|(target, id, title)| {
                    Self::session_segment(
                        id,
                        title,
                        target == section,
                        cx,
                        cx.listener(move |this, _, window, cx| {
                            if target != SessionSection::Context
                                && this
                                    .details
                                    .as_ref()
                                    .and_then(|details| details.search.as_ref())
                                    .is_some_and(|search| {
                                        search.focus_handle(cx).contains_focused(window, cx)
                                    })
                            {
                                this.message_editor.focus_handle(cx).focus(window, cx);
                            }
                            this.select_session_section(target, cx)
                        }),
                    )
                }),
            );
        Some(tabs.into_any_element())
    }

    pub(super) fn render_session_details(
        &self,
        width: Option<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let details = self.details.as_ref()?;
        let section = details.section;
        let colors = cx.theme().colors();
        let side_panel = width.is_some();
        let content = v_flex()
            .id(("session-section", section as usize))
            .debug_selector(|| "session-content".into())
            .track_scroll(&details.scroll)
            .w_full()
            .min_h_0()
            .px_3()
            .gap(px(2.))
            .flex_1()
            .overflow_y_scroll()
            .child(div().flex_none().h_2());
        let content = match section {
            SessionSection::Overview => self.render_overview(content, details, cx),
            SessionSection::Context => self.render_resources(
                content
                    .child(Self::section_heading(ui::t("Tools and connections"), cx))
                    .children(self.render_ide_access(cx)),
                details,
                cx,
            ),
            SessionSection::Changes => self.render_change_actions(content, cx),
            SessionSection::Usage => self.render_usage(content, details, cx),
        };
        Some(
            v_flex()
                .id("session-details")
                .debug_selector(|| "session-details".into())
                .min_h_0()
                .min_w_0()
                .when_some(width, |panel, width| {
                    panel
                        .debug_selector(|| "session-details-side".into())
                        .flex_none()
                        .relative()
                        .w(width)
                        .child(self.details_splitter(cx))
                        .h_full()
                        .border_l_1()
                })
                .when(!side_panel, |panel| {
                    panel
                        .absolute()
                        .top_0()
                        .bottom_0()
                        .right_0()
                        .w_full()
                        .max_w(rems(26.))
                        .occlude()
                        .border_l_1()
                })
                .border_color(colors.border_variant)
                .bg(if self.in_agent_workspace(cx) {
                    colors.editor_background
                } else {
                    colors.panel_background
                })
                .when(!side_panel, |panel| {
                    panel.child(
                        h_flex()
                            .debug_selector(|| "session-tabs".into())
                            .px_3()
                            .py_1p5()
                            .flex_none()
                            .w_full()
                            .gap_1()
                            .children(self.render_session_tabs(cx))
                            .when(
                                matches!(
                                    self.thread.read(cx).status(),
                                    ThreadStatus::Generating | ThreadStatus::Unconfirmed
                                ),
                                |row| {
                                    row.child(
                                        IconButton::new("stop-in-details", IconName::Stop)
                                            .icon_color(Color::Error)
                                            .size(ButtonSize::Medium)
                                            .tab_index(0isize)
                                            .aria_label(ui::t("Stop Generation"))
                                            .tooltip(Tooltip::text(ui::t("Stop Generation")))
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.cancel_generation(cx)
                                            })),
                                    )
                                },
                            )
                            .when(!self.in_agent_workspace(cx), |row| {
                                row.child(
                                    div().debug_selector(|| "session-close".into()).child(
                                        IconButton::new("close-details", IconName::Close)
                                            .icon_color(Color::Muted)
                                            .icon_size(IconSize::Small)
                                            .tab_index(0isize)
                                            .aria_label(ui::t("Close"))
                                            .tooltip(Tooltip::text(ui::t("Close")))
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.toggle_details(cx);
                                                this.message_editor
                                                    .focus_handle(cx)
                                                    .focus(window, cx);
                                            })),
                                    ),
                                )
                            }),
                    )
                })
                .when(section == SessionSection::Context, |panel| {
                    if let Some(search) = details.search.as_ref() {
                        panel.child(self.resource_search_field(search, cx))
                    } else {
                        let title = ui::t("Search skills, commands and tools…");
                        panel.child(
                            div()
                                .flex_none()
                                .mx_3()
                                .mt_2()
                                .rounded_md()
                                .bg(colors.element_background.opacity(0.65))
                                .debug_selector(|| "resource-search-toggle".into())
                                .child(
                                    ButtonLike::new("resource-search-toggle")
                                        .full_width()
                                        .tab_index(0isize)
                                        .height(rems(2.).into())
                                        .aria_label(title)
                                        .child(
                                            h_flex()
                                                .w_full()
                                                .min_w_0()
                                                .px_1()
                                                .gap_1p5()
                                                .text_left()
                                                .child(
                                                    Icon::new(IconName::MagnifyingGlass)
                                                        .size(IconSize::Small)
                                                        .color(Color::Muted),
                                                )
                                                .child(
                                                    Label::new(title)
                                                        .size(LabelSize::Small)
                                                        .color(Color::Muted)
                                                        .truncate(),
                                                ),
                                        )
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.toggle_resource_search(window, cx)
                                        })),
                                ),
                        )
                    }
                })
                .child(
                    content
                        .child(div().flex_none().h_4())
                        .vertical_scrollbar_for(&details.scroll, window, cx),
                )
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

impl ThreadView {
    fn session_facts(&self, cx: &Context<Self>) -> Option<Div> {
        use agent_servers::session::{Content, Execution, Origin, ToolKind};
        let tools = agent_servers::SessionTools::for_thread(&self.thread, cx)?;
        let (phase, changes, command, history, routes) = tools.facts.with(|state| {
            let turn = state.turns.last();
            let phase = if !state.pending.is_empty() {
                Some(format!(
                    "{} · {}",
                    ui::t("Needs input"),
                    state.pending.len()
                ))
            } else {
                state.execution().map(|status| {
                    match status {
                        Execution::Submitting => ui::t("Sending"),
                        Execution::Running => ui::t("Running"),
                        Execution::Stopping => ui::t("Stopping"),
                        Execution::Finalizing => ui::t("Finalizing"),
                        Execution::Succeeded => ui::t("Completed"),
                        Execution::Failed => ui::t("Failed"),
                        Execution::Cancelled => ui::t("Canceled"),
                        Execution::Unconfirmed => ui::t("Result unconfirmed"),
                    }
                    .to_owned()
                })
            };
            let items = turn
                .into_iter()
                .flat_map(|turn| turn.order.iter().filter_map(|id| turn.items.get(id)));
            let mut changes = 0;
            let mut command = None;
            for item in items {
                if let Content::Tool(tool) = &item.content {
                    changes += tool.changes.len();
                    if tool.kind == ToolKind::Command
                        && let Some(exit) = tool.exit_code
                    {
                        command = Some(format!("{} {exit} · {}", ui::t("Exit code"), tool.title));
                    }
                }
            }
            (
                phase,
                changes,
                command,
                turn.is_some_and(|turn| turn.origin == Origin::History),
                state.capabilities.contains(&"plan-mode".to_owned()),
            )
        });
        Some(
            v_flex()
                .min_w_0()
                .flex_none()
                .when_some(phase, |column, phase| {
                    column.child(Self::session_row(ui::t("Current turn"), phase))
                })
                .when(changes > 0, |column| {
                    column.child(Self::session_row(
                        ui::t("File changes"),
                        changes.to_string(),
                    ))
                })
                .when_some(command, |column, command| {
                    column.child(Self::session_row(ui::t("Command"), command))
                })
                .when(history, |column| {
                    column.child(Self::session_row(
                        ui::t("History"),
                        ui::t("Temporary output may be unavailable").into(),
                    ))
                })
                .when(routes, |column| {
                    column.child(Self::session_row(ui::t("Plan mode"), "/plan".into()))
                }),
        )
    }

    fn render_ide_access(&self, cx: &Context<Self>) -> Option<Div> {
        let thread = self.thread.read(cx);
        let connection = thread.connection();
        let tools = agent_servers::SessionTools::for_thread(&self.thread, cx);
        let mut area = v_flex()
            .min_w_0()
            .flex_none()
            .gap_1()
            .child(self.session_identity(cx))
            .when_some(
                connection.runtime_summary(thread.session_id()),
                |area, summary| {
                    area.child(
                        div()
                            .px_1p5()
                            .text_ui_sm(cx)
                            .text_color(cx.theme().colors().text_muted)
                            .child(summary),
                    )
                },
            )
            .when_some(
                agent_servers::NativePermissions::for_thread(&self.thread, cx),
                |area, permissions| {
                    area.child(Self::session_row(
                        ui::t("Runtime permissions"),
                        PermissionChoice::codex(permissions.selected())
                            .title
                            .to_string(),
                    ))
                },
            )
            .child(Self::section_heading(ui::t("IDE tools"), cx))
            .when(agent_servers::resources::needs_verification(&self.thread,cx),|area|{
                area.child(div().px_1p5().child(Label::new(ui::t("Check the target before retrying. The operation may have completed.")).size(LabelSize::Small).color(Color::Warning)))
            });
        use agent_servers::AcpIdeStatus;
        let (tools, status, revoked, last_read) = if let Some(tools) =
            tools.filter(|tools| tools.available)
        {
            let awaiting = tools.facts.with(|facts| {
                facts
                    .pending
                    .values()
                    .any(|request| request.kind == agent_servers::session::RequestKind::IdeRead)
            });
            let status = if tools.revoked() {
                ui::t("Revoked")
            } else if awaiting {
                ui::t("Awaiting approval")
            } else {
                ui::t("Ask each time")
            };
            let revoked = tools.revoked();
            let last_read = tools.last_read();
            (ProjectAccess::Native(tools), status, revoked, last_read)
        } else if let Some(tools) = agent_servers::AcpIdeTools::for_thread(&self.thread, cx) {
            let state = tools.status();
            let status = match state {
                AcpIdeStatus::NotDiscovered => ui::t("Not discovered"),
                AcpIdeStatus::UnverifiedSource => ui::t("Unknown session"),
                AcpIdeStatus::AwaitingApproval => ui::t("Awaiting approval"),
                AcpIdeStatus::Revoked => ui::t("Revoked"),
                AcpIdeStatus::Disconnected => ui::t("Disconnected"),
                AcpIdeStatus::Restricted => ui::t("Project access restricted"),
                AcpIdeStatus::Discovered if tools.last_read().is_some() => ui::t("Ask each time"),
                AcpIdeStatus::Discovered => ui::t("Discovered"),
            };
            let reason = match state {
                AcpIdeStatus::NotDiscovered => Some(ui::t(
                    "The agent has not discovered this tool. You can preview and attach context instead.",
                )),
                AcpIdeStatus::UnverifiedSource => Some(ui::t(
                    "The agent did not identify the calling session. Preview and attach context instead.",
                )),
                AcpIdeStatus::Disconnected | AcpIdeStatus::Restricted => Some(ui::t(
                    "Reopen this session in a trusted local folder to reconnect.",
                )),
                _ => None,
            };
            if let Some(reason) = reason {
                area = area.child(
                    div().px_1p5().child(
                        Label::new(reason)
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                    ),
                );
            }
            if matches!(state, AcpIdeStatus::Disconnected | AcpIdeStatus::Restricted) {
                return Some(area.child(Self::session_row(
                    ui::t("IDE project overview"),
                    status.to_owned(),
                )));
            }
            let last_read = tools.last_read();
            (
                ProjectAccess::Acp(tools),
                status,
                state == AcpIdeStatus::Revoked,
                last_read,
            )
        } else {
            area = area.child(Self::session_row(
                ui::t("IDE project overview"),
                ui::t("Not supported").to_owned(),
            ));
            if connection.protocol_version().is_some() {
                area = area.child(
                    div().px_1p5().child(
                        Label::new(ui::t(
                            "No compatible IDE connection. Preview and attach context instead.",
                        ))
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                    ),
                );
            }
            return Some(area);
        };
        area = area.child(Self::session_row(ui::t("IDE project overview"), status.to_string()))
            .child(div().px_1p5().child(Label::new(ui::t("Project overview shares only the indexed file count. Each read requires approval.")).size(LabelSize::Small).color(Color::Muted)))
            .when_some(last_read, |area, seconds| {
                area.child(Self::session_row(ui::t("Last approved read"), usage::local_time(seconds)))
            });
        let label = if revoked {
            ui::t("Ask again")
        } else {
            ui::t("Revoke access")
        };
        let code_available = match &tools {
            ProjectAccess::Native(_) => !revoked,
            ProjectAccess::Acp(access) => matches!(
                access.status(),
                agent_servers::AcpIdeStatus::Discovered
                    | agent_servers::AcpIdeStatus::AwaitingApproval
            ),
        };
        let check = tools.clone();
        Some(
            area.child(
                h_flex()
                    .min_w_0()
                    .flex_wrap()
                    .justify_between()
                    .px_1p5()
                    .child(
                        Button::new("verify-ide-connection", ui::t("Check connection"))
                            .label_size(LabelSize::Small)
                            .tab_index(0isize)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                let available = check.verify(cx).is_ok();
                                if let Some(details) = &mut this.details {
                                    details.ide_checked = Some(available);
                                }
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("ide-project-authorization", label)
                            .label_size(LabelSize::Small)
                            .tab_index(0isize)
                            .tooltip(Tooltip::text(ui::t(
                                "Each read requires approval. Access ends when the session closes.",
                            )))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if let Some(details) = &mut this.details {
                                    details.ide_checked = None;
                                }
                                if let Err(error) = tools.toggle(cx) {
                                    this.handle_thread_error(error, cx);
                                }
                                cx.notify();
                            })),
                    ),
            )
            .when_some(
                self.details
                    .as_ref()
                    .and_then(|details| details.ide_checked),
                |area, available| {
                    area.child(Self::session_row(
                        ui::t("Connection"),
                        if available {
                            ui::t("Connected")
                        } else {
                            ui::t("Not connected")
                        }
                        .to_owned(),
                    ))
                },
            )
            .when(code_available, |area| {
                area.child(self.render_code_tools(cx))
                    .child(self.render_resource_grants(cx))
            }),
        )
    }
}
