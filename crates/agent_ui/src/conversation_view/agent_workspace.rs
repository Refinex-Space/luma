use super::*;
use std::sync::LazyLock;

static FJORD: LazyLock<Arc<gpui::Image>> = LazyLock::new(|| {
    Arc::new(gpui::Image::from_bytes(
        gpui::ImageFormat::Svg,
        include_bytes!("../../../../assets/brand/fjord.svg").to_vec(),
    ))
});

pub(super) fn render_heading(project: &Project, editor: &Entity<MessageEditor>, cx: &App) -> Div {
    let project_name = project
        .worktree_root_names(cx)
        .collect::<Vec<_>>()
        .join(", ");
    let heading = if project_name.is_empty() {
        ui::t("What would you like to work on?").to_owned()
    } else {
        ui::t("What would you like to do in {project}?").replace("{project}", &project_name)
    };
    let focus_handle = editor.focus_handle(cx);
    v_flex()
        .debug_selector(|| "agent-workspace-heading".into())
        .min_h_0()
        .overflow_hidden()
        .items_center()
        .justify_end()
        .gap_4()
        .px_2()
        .pb_3()
        .on_mouse_down(gpui::MouseButton::Left, move |_, window, cx| {
            window.prevent_default();
            focus_handle.focus(window, cx);
        })
        .child(img(FJORD.clone()).size(rems_from_px(56_f32)).flex_none())
        .child(
            div()
                .max_w_full()
                .text_size(rems_from_px(22_f32))
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_center()
                .line_clamp(2)
                .text_ellipsis()
                .child(heading),
        )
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
                            .start_icon(Icon::new(icon).size(IconSize::Small).color(Color::Muted))
                            .color(Color::Muted)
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
    pub(crate) fn has_local_draft(&self, cx: &App) -> bool {
        self.local_draft
            .as_ref()
            .is_some_and(|editor| !editor.read(cx).is_empty(cx))
    }

    fn connect_local_draft(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !matches!(self.server_state, ServerState::LocalDraft) {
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
        let label = ui::t("Connect to {agent}").replace("{agent}", &name);
        v_flex()
            .size_full()
            .justify_center()
            .child(render_heading(self.project.read(cx), editor, cx))
            .child(
                v_flex()
                    .border_1()
                    .border_color(cx.theme().colors().border)
                    .rounded_xl()
                    .bg(cx.theme().colors().elevated_surface_background)
                    .mx_2()
                    .p_3()
                    .gap_2()
                    .child(editor.clone())
                    .child(
                        h_flex().justify_end().child(
                            div().debug_selector(|| "connect-local-agent".into()).child(
                                Button::new("connect-local-agent", label)
                                    .tab_index(0isize)
                                    .style(ButtonStyle::Filled)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.connect_local_draft(window, cx)
                                    })),
                            ),
                        ),
                    ),
            )
            .child(render_shortcuts(&self.workspace, editor, cx).mt_2())
    }
}
