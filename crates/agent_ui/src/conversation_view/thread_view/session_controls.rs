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
}

#[derive(Default)]
pub(super) struct SessionDetails {
    operations: operations::Operations,
    quota: Vec<String>,
    pub(super) account: Option<language_model::AccountQuota>,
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
    show_skills: bool,
    section: SessionSection,
}

struct PermissionChoice {
    selector: &'static str,
    title: &'static str,
    hint: &'static str,
    icon: IconName,
    warning: bool,
}

impl PermissionChoice {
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
                            .text_color(
                                crate::ui::control_label(
                                    cx.theme().colors().elevated_surface_background,
                                    cx,
                                )
                                .color(cx),
                            )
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

    fn picker(self, compact: bool, cx: &App) -> PopoverMenu<ContextMenu> {
        let color = if self.warning {
            Color::Warning
        } else {
            crate::ui::control_label(cx.theme().colors().panel_background, cx)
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
            .selected_label_color(Color::Custom(ui::utils::ensure_minimum_contrast(
                Color::Selected.color(cx),
                cx.theme().colors().panel_background,
                65.,
            )))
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
        let provider = agent_servers::NativeProvider::from_id(&self.agent_id)?;
        let picker = self.runtime_permission_picker(provider, compact, cx);
        Some(
            div()
                .debug_selector(|| "composer-permissions".into())
                .child(picker.with_handle(self.permission_dropdown_handle.clone()))
                .into_any_element(),
        )
    }

    pub(super) fn toggle_details(&mut self, cx: &mut Context<Self>) {
        if self.details.take().is_none() {
            self.checks.visible = None;
            self.details = Some(SessionDetails::default());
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

    fn refresh_quota(&mut self, cx: &mut Context<Self>) {
        let Some(details) = &mut self.details else {
            return;
        };
        details.loading = None;
        details.auth_observer = None;
        details.account = None;
        details.can_refresh = false;
        details.quota.clear();
        cx.notify();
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

    fn memory_workspace_available(&self, cx: &App) -> bool {
        let thread = self.thread.read(cx);
        let project = thread.project().read(cx);
        !self.is_subagent()
            && ide_ai::browser::trusted_project(project, cx)
            && project.visible_worktrees(cx).any(|tree| {
                let tree = tree.read(cx);
                !tree.is_single_file()
                    && thread.work_dirs().is_none_or(|dirs| {
                        dirs.paths()
                            .iter()
                            .any(|path| path == tree.abs_path().as_ref())
                    })
            })
    }

    fn project_memory_path(&self, cx: &mut App) -> Option<ProjectPath> {
        if !self.memory_workspace_available(cx) {
            return None;
        }
        let project = self.thread.read(cx).project().clone();
        let path = ide_ai::project_memory_path(&project, cx)?;
        let worktree = project.read(cx).worktree_for_id(path.worktree_id, cx)?;
        if self.thread.read(cx).work_dirs().is_some_and(|dirs| {
            !dirs
                .paths()
                .iter()
                .any(|root| root == worktree.read(cx).abs_path().as_ref())
        }) {
            return None;
        }
        Some(path)
    }

    fn preview_project_memory(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.owns_composer(cx) || !self.can_edit_session_draft(cx) {
            return;
        }
        let Some(path) = self.project_memory_path(cx) else {
            self.handle_thread_error(
                anyhow!(
                    "{}",
                    ui::t("Project memory is unavailable for this folder.")
                ),
                cx,
            );
            return;
        };
        let draft = self.message_editor.read(cx).draft_revision(cx);
        let generation = self.thread.read(cx).activity_generation();
        let project = self.thread.read(cx).project().clone();
        let task = project.update(cx, |project, cx| project.open_buffer(path.clone(), cx));
        cx.spawn_in(window, async move |this, cx| {
            let buffer = match task.await {
                Ok(buffer) => buffer,
                Err(error) => {
                    this.update(cx, |this, cx| this.handle_thread_error(error, cx))
                        .log_err();
                    return;
                }
            };
            let current = |view: &Self, cx: &mut Context<Self>| {
                view.owns_composer(cx)
                    && view.can_edit_session_draft(cx)
                    && view.thread.read(cx).activity_generation() == generation
                    && view.message_editor.read(cx).draft_revision(cx) == draft
                    && !view.message_editor.read(cx).is_composing(cx)
                    && view.project_memory_path(cx).as_ref() == Some(&path)
                    && project.read(cx).get_open_buffer(&path, cx).as_ref() == Some(&buffer)
            };
            let preview = this.update_in(cx, |this, window, cx| {
                if !current(this, cx) {
                    return None;
                }
                let source = buffer.read(cx);
                if source.len() > 8 * 1024 {
                    this.handle_thread_error(
                        anyhow!(
                            "{}",
                            ui::t(
                                "Project memory exceeds 8 KB. Open the file and share a selection."
                            )
                        ),
                        cx,
                    );
                    return None;
                }
                let text = source.text();
                let version = source.version();
                if text.trim().is_empty() || !crate::resources::safe(&text) {
                    this.handle_thread_error(
                        anyhow!(
                            "{}",
                            ui::t("Review empty or sensitive project memory before sharing.")
                        ),
                        cx,
                    );
                    return None;
                }
                let title = ui::t("Attach project memory to the {agent} draft?")
                    .replace("{agent}", this.agent_display_name.as_ref());
                let answer = window.prompt(
                    gpui::PromptLevel::Info,
                    &title,
                    Some(&text),
                    &[
                        gpui::PromptButton::cancel(ui::t("Cancel")),
                        gpui::PromptButton::new(ui::t("Add to draft")),
                    ],
                    cx,
                );
                Some((text, version, answer))
            });
            let Ok(Some((text, version, answer))) = preview else {
                return;
            };
            if !matches!(answer.await, Ok(1)) {
                return;
            }
            this.update_in(cx, |this, window, cx| {
                if !current(this, cx) || buffer.read(cx).version() != version {
                    this.handle_thread_error(
                        anyhow!(
                            "{}",
                            ui::t("The draft or memory changed. Preview it again.")
                        ),
                        cx,
                    );
                    return;
                }
                this.message_editor.update(cx, |editor, cx| {
                    let end = editor.text(cx).len();
                    editor.set_cursor_offset(end, window, cx);
                    let separator = if end == 0 { "" } else { "\n\n" };
                    editor.insert_text(&format!("{separator}.luma/memory.md\n{text}"), window, cx);
                    editor.focus_handle(cx).focus(window, cx);
                });
            })
            .log_err();
        })
        .detach();
    }

    fn open_project_memory(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(path) = self.project_memory_path(cx) else {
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
        let name = self
            .config_options_view
            .as_ref()
            .and_then(|config| {
                config
                    .read(cx)
                    .selected_label(acp_v2::SessionConfigOptionCategory::Model)
            })
            .or_else(|| self.current_model_id(cx))
            .unwrap_or_else(|| ui::t("Not selected").to_owned());
        let runtime = agent_servers::NativeProvider::from_id(&self.agent_id);
        let provider = runtime.is_none().then(|| {
            match connection.protocol_version() {
                Some(ProtocolVersion::V1) => "ACP v1",
                Some(ProtocolVersion::V2) => "ACP v2",
                _ => "ACP",
            }
            .to_owned()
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
        let capabilities = self.session_capabilities.read();
        let query = details
            .search
            .as_ref()
            .map(|editor| editor.read(cx).text(cx).trim().to_lowercase())
            .unwrap_or_default();
        let searching = !query.is_empty();
        let matches = |value: &str| !searching || value.to_lowercase().contains(&query);
        let mut area = content;
        if !searching && self.memory_workspace_available(cx) {
            area = area
                .child(Self::section_heading(ui::t("Project memory"), cx))
                .child(
                    Self::detail_action(
                        "edit-agent-memory",
                        IconName::AgentMemory,
                        ".luma/memory.md",
                        ui::t("Edit"),
                        IconName::ArrowUpRight,
                    )
                    .aria_label(ui::t("Project memory"))
                    .tooltip(Tooltip::text(ui::t(
                        "Edit project memory. Share notes from a preview when needed.",
                    )))
                    .on_click(
                        cx.listener(|this, _, window, cx| this.open_project_memory(window, cx)),
                    ),
                )
                .child(
                    Self::detail_action(
                        "preview-agent-memory",
                        IconName::FileTextOutlined,
                        ui::t("Preview project memory"),
                        "",
                        IconName::Eye,
                    )
                    .disabled(!self.can_edit_session_draft(cx))
                    .on_click(
                        cx.listener(|this, _, window, cx| this.preview_project_memory(window, cx)),
                    ),
                );
        }
        let skills = capabilities.available_skills();
        let commands = capabilities.available_commands();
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
        };
        let icon = match group {
            ResourceGroup::Skills => IconName::AgentSkill,
            ResourceGroup::Commands => IconName::Command,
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
    fn can_edit_session_draft(&self, cx: &App) -> bool {
        let thread = self.thread.read(cx);
        !self.is_submitting_draft()
            && !self.message_editor.read(cx).is_composing(cx)
            && !self.has_queued_messages()
            && !self.show_external_source_prompt_warning
            && !thread.has_unsettled_submissions()
            && thread.status() == ThreadStatus::Idle
            && !thread.is_waiting_for_confirmation()
            && !self.message_editor.read(cx).editor().read(cx).read_only(cx)
            && self.editing_message.is_none()
            && !self.is_subagent()
            && !thread.is_observation_closed()
            && thread.is_idle_for_retention()
            && self
                .workspace
                .upgrade()
                .is_some_and(|workspace| workspace.read(cx).project() == thread.project())
    }

    pub(super) fn can_run_work_action(&self, cx: &App) -> bool {
        self.can_edit_session_draft(cx)
            && self
                .work_plan
                .permits(&self.agent_id, self.thread.read(cx), cx)
    }
}

mod work_steps;
pub(super) use work_steps::WorkPlanState;
pub(crate) use work_steps::{forget_work_plan, has_work_plan};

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

#[cfg(test)]
mod memory_tests {
    use crate::conversation_view::tests::{
        StubAgentServer, active_thread, add_to_workspace_with_size, init_test,
        setup_conversation_view_with_initial_content_opt,
    };
    use gpui::TestAppContext;

    #[gpui::test]
    async fn project_memory_attaches_only_the_reviewed_version_to_the_original_draft(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let (conversation, cx) = setup_conversation_view_with_initial_content_opt(
            StubAgentServer::default_response(),
            None,
            true,
            cx,
        )
        .await;
        add_to_workspace_with_size(conversation.clone(), true, cx);
        let view = active_thread(&conversation, cx);
        let (project, path, editor) = view.update(cx, |view, cx| {
            (
                view.thread.read(cx).project().clone(),
                view.project_memory_path(cx).expect("trusted memory path"),
                view.message_editor.clone(),
            )
        });
        let buffer = project
            .update(cx, |project, cx| project.open_buffer(path, cx))
            .await
            .expect("memory buffer");
        buffer.update(cx, |buffer, cx| {
            buffer.set_text("Check the README first", cx);
        });
        editor.update_in(cx, |editor, window, cx| {
            editor.set_text("Draft", window, cx)
        });
        cx.run_until_parked();
        for change in ["cancel", "source", "draft", "confirmed"] {
            view.update_in(cx, |view, window, cx| {
                view.preview_project_memory(window, cx)
            });
            cx.run_until_parked();
            if change == "source" {
                buffer.update(cx, |buffer, cx| {
                    buffer.set_text("Updated note", cx);
                });
            } else if change == "draft" {
                editor.update_in(cx, |editor, window, cx| {
                    editor.set_text("Updated draft", window, cx)
                });
            }
            cx.simulate_prompt_answer(if change == "cancel" {
                ui::t("Cancel")
            } else {
                ui::t("Add to draft")
            });
            cx.run_until_parked();
            let expected = match change {
                "draft" => "Updated draft",
                "confirmed" => "Updated draft\n\n.luma/memory.md\nUpdated note",
                _ => "Draft",
            };
            assert_eq!(
                editor.read_with(cx, |editor, cx| editor.text(cx)),
                expected,
                "{change}"
            );
            view.update(cx, |view, cx| {
                assert!(view.thread.read(cx).entries().is_empty());
                assert!(view.thread.read(cx).latest_submission_id().is_none());
                if matches!(change, "draft" | "source") {
                    assert!(view.thread_error.is_some());
                    view.clear_thread_error(cx);
                }
            });
        }
        buffer.update(cx, |buffer, cx| {
            buffer.set_text("password: private-example", cx);
        });
        view.update_in(cx, |view, window, cx| {
            view.preview_project_memory(window, cx)
        });
        cx.run_until_parked();
        view.read_with(cx, |view, cx| {
            assert!(view.thread_error.is_some());
            assert_eq!(
                view.message_editor.read(cx).text(cx),
                "Updated draft\n\n.luma/memory.md\nUpdated note"
            );
        });
    }
}
