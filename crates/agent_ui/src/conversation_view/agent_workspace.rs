use super::*;

pub(super) fn render_heading(project: &Project, editor: &Entity<MessageEditor>, cx: &App) -> Div {
    let project_name = project
        .worktree_root_names(cx)
        .collect::<Vec<_>>()
        .join(", ");
    let focus_handle = editor.focus_handle(cx);
    h_flex()
        .debug_selector(|| "agent-workspace-heading".into())
        .min_h_0()
        .min_w_0()
        .justify_center()
        .gap_2()
        .px_3()
        .pb_1()
        .on_mouse_down(gpui::MouseButton::Left, move |_, window, cx| {
            window.prevent_default();
            focus_handle.focus(window, cx);
        })
        .when(!project_name.is_empty(), |row| {
            row.child(
                Icon::new(IconName::Folder)
                    .size(IconSize::Small)
                    .color(Color::Muted),
            )
            .child(
                Label::new(project_name)
                    .color(crate::ui::control_label(
                        cx.theme().colors().panel_background,
                        cx,
                    ))
                    .truncate(),
            )
        })
}

pub(super) fn render_shortcuts(
    workspace: &WeakEntity<Workspace>,
    editor: &Entity<MessageEditor>,
    cx: &App,
) -> Div {
    let active_path = workspace.upgrade().and_then(|workspace| {
        let workspace = workspace.read(cx);
        let path = workspace.active_item(cx)?.project_path(cx)?;
        let entry = workspace.project().read(cx).entry_for_path(&path, cx)?;
        (!entry.is_dir()).then_some(path)
    });
    let colors = cx.theme().colors();
    let foreground = crate::ui::control_label(colors.panel_background, cx);
    let shortcuts = [
        (
            "explain-current-file",
            IconName::File,
            ui::t("Explain current file"),
            ui::t("Explain the purpose and main logic of this file."),
            true,
        ),
        (
            "review-workspace",
            IconName::ListTodo,
            ui::t("Review Changes"),
            ui::t("Review the uncommitted changes in this workspace for bugs and missing tests."),
            false,
        ),
        (
            "add-tests",
            IconName::Terminal,
            ui::t("Add tests"),
            ui::t("Add tests for the current changes, including edge cases."),
            false,
        ),
    ];
    h_flex()
        .debug_selector(|| "agent-workspace-shortcuts".into())
        .w_full()
        .px_1()
        .flex_wrap()
        .justify_center()
        .gap_2()
        .mt_1()
        .children(
            shortcuts
                .into_iter()
                .map(|(id, icon, label, prompt, needs_file)| {
                    let path = active_path.clone().filter(|_| needs_file);
                    let editor = editor.clone();
                    let missing_file = needs_file && path.is_none();
                    div().debug_selector(move || id.into()).child(
                        Button::new(id, label)
                            .tab_index(0isize)
                            .size(ButtonSize::Medium)
                            .style(ButtonStyle::OutlinedGhost)
                            .label_size(LabelSize::Small)
                            .start_icon(Icon::new(icon).size(IconSize::Small).color(
                                if missing_file {
                                    Color::Disabled
                                } else {
                                    foreground
                                },
                            ))
                            .color(foreground)
                            .disabled(missing_file)
                            .tooltip(Tooltip::text(if missing_file {
                                ui::t("Open a file to explain it")
                            } else {
                                prompt
                            }))
                            .on_click(move |_, window, cx| {
                                if missing_file {
                                    return;
                                }
                                append_prompt(&editor, prompt, path.clone(), window, cx);
                            }),
                    )
                }),
        )
}

fn append_prompt(
    editor: &Entity<MessageEditor>,
    prompt: &str,
    path: Option<ProjectPath>,
    window: &mut Window,
    cx: &mut App,
) {
    editor.update(cx, |editor, cx| {
        if editor.editor().read(cx).read_only(cx) {
            return;
        }
        let text = editor.text(cx);
        editor.set_cursor_offset(text.len(), window, cx);
        if !text.is_empty() && !text.ends_with('\n') {
            editor.insert_text("\n", window, cx);
        }
        if let Some(path) = path {
            editor.insert_dragged_files(vec![path], Vec::new(), window, cx);
        }
        editor.insert_text(prompt, window, cx);
        editor.focus_handle(cx).focus(window, cx);
    });
}

impl ConversationView {
    pub(crate) fn local_draft_editor(&self) -> Option<&Entity<MessageEditor>> {
        self.local_draft.as_ref()
    }

    pub(super) fn new_local_editor(
        workspace: &WeakEntity<Workspace>,
        project: &Entity<Project>,
        target: &Agent,
        roots: Option<&PathList>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<MessageEditor> {
        cx.new(|cx| {
            // An unconnected draft has no negotiated transport. Keep embedded
            // selections intact locally until a real session supplies its capabilities.
            let mut capabilities = SessionCapabilities::default();
            capabilities.set_prompt_capabilities(
                acp_v2::PromptCapabilities::new()
                    .embedded_context(acp_v2::PromptEmbeddedContextCapabilities::new()),
            );
            let mut editor = MessageEditor::new(
                workspace.clone(),
                project.downgrade(),
                None,
                Arc::new(RwLock::new(capabilities)),
                target.id(),
                ui::t("Describe a task, @ to include files"),
                EditorMode::AutoHeight {
                    min_lines: AgentSettings::get_global(cx).message_editor_min_lines,
                    max_lines: Some(AgentSettings::get_global(cx).set_message_editor_max_lines()),
                },
                window,
                cx,
            );
            editor.bind_context_worktree(roots);
            editor
        })
    }

    pub(super) fn render_offline_editor(
        &self,
        editor: &Entity<MessageEditor>,
        cx: &Context<Self>,
    ) -> Div {
        v_flex()
            .debug_selector(|| "local-agent-editor".into())
            .w_full()
            .min_w_0()
            .min_h_0()
            .p_3()
            .child(
                v_flex()
                    .w_full()
                    .min_h_0()
                    .border_1()
                    .border_color(cx.theme().colors().border_variant)
                    .rounded_xl()
                    .bg(cx.theme().colors().elevated_surface_background)
                    .p_3()
                    .gap_2()
                    .child(editor.clone())
                    .child(
                        h_flex()
                            .w_full()
                            .min_w_0()
                            .justify_between()
                            .flex_wrap()
                            .gap_1()
                            .child(
                                Label::new(ui::t("Local draft · Not sent"))
                                    .size(LabelSize::Small)
                                    .color(crate::ui::control_label(
                                        cx.theme().colors().elevated_surface_background,
                                        cx,
                                    )),
                            )
                            .when(
                                matches!(
                                    self.server_state,
                                    ServerState::LocalDraft | ServerState::LoadError { .. }
                                ),
                                |row| row.child(self.render_local_enhancer(editor, cx)),
                            ),
                    ),
            )
    }

    pub(crate) fn has_local_draft(&self, cx: &App) -> bool {
        self.local_draft
            .as_ref()
            .is_some_and(|editor| !editor.read(cx).is_empty(cx))
    }

    pub(crate) fn connect_local_draft(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !matches!(self.server_state, ServerState::LocalDraft)
            || self.connection_key.is_legacy_history()
            || self
                .connection_key
                .unavailable_reason(self.project.read(cx), cx)
                .is_some()
        {
            return;
        }
        let state = Self::initial_state(
            self.agent.clone(),
            self.connection_store.clone(),
            self.connection_key.clone(),
            None,
            self.local_draft_dirs.clone(),
            None,
            self.project.clone(),
            None,
            AgentThreadSource::AgentWorkspace,
            true,
            window,
            cx,
        );
        self.focus_handle.focus(window, cx);
        self.set_server_state(state, cx);
    }

    pub(super) fn render_local_draft(&self, cx: &Context<Self>) -> Div {
        let Some(editor) = self.local_draft.as_ref() else {
            return div();
        };
        let name = match &self.connection_key {
            Agent::Custom { id } => self
                .agent_server_store
                .read(cx)
                .agent_display_name(id)
                .map(Agent::external_label)
                .unwrap_or_else(|| self.connection_key.label()),
            agent => agent.label(),
        };
        let legacy = self.connection_key.is_legacy_history();
        let reason = self
            .connection_key
            .unavailable_reason(self.project.read(cx), cx);
        let claude = matches!(
            self.connection_key,
            Agent::NativeRuntime(agent_servers::NativeProvider::Claude)
        );
        let label = if legacy {
            ui::t("Choose an agent").to_string()
        } else if reason.is_some() {
            ui::t("Open Settings").to_string()
        } else {
            ui::t("Connect to {agent}").replace("{agent}", &name)
        };
        v_flex()
            .size_full().min_w_0().justify_center()
            .child(render_heading(self.project.read(cx), editor, cx))
            .child(self.render_offline_editor(editor,cx))
            .when_some(reason.clone(), |area, reason| area.child(
                div().px_3().pb_2().child(Label::new(reason).size(LabelSize::Small))
            ))
            .when(claude, |area| area.child(div().px_3().pb_2().child(
                Label::new(ui::t("Claude Code subscriptions use Terminal. Chat uses the configured SDK account."))
                    .size(LabelSize::Small))))
            .child(h_flex().px_3().justify_end().gap_2().flex_wrap()
                .when(claude, |row| row.child(Button::new("open-claude-terminal",ui::t("New terminal session"))
                    .tab_index(0isize).on_click(cx.listener(|this,_,window,cx| {
                        if let Some(panel) = this.workspace.upgrade().and_then(|workspace| workspace.read(cx).panel::<AgentPanel>(cx)) {
                            panel.update(cx, |panel,cx| panel.new_agent_terminal(agent_servers::NativeProvider::Claude, AgentThreadSource::AgentPanel,window,cx));
                        }
                    }))))
                .child(div().debug_selector(|| "connect-local-agent".into()).child(
                    Button::new("connect-local-agent", label).tab_index(0isize).style(ButtonStyle::Filled)
                    .on_click(cx.listener(move |this,_,window,cx| {
                        if legacy {
                            window.dispatch_action(Box::new(crate::ToggleNewThreadMenu), cx);
                        } else if reason.is_some() {
                            window.dispatch_action(Box::new(zed_actions::OpenSettingsAt {
                                path: if matches!(this.connection_key,Agent::NativeRuntime(_)) { "native_runtimes" } else { "agent_servers" }.into(),
                                target: None,
                            }),cx);
                        } else {
                            this.connect_local_draft(window,cx);
                        }
                    }))
                )))
            .child(render_shortcuts(&self.workspace, editor, cx).mt_2())
    }
}
