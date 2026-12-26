use super::*;
use crate::message_editor::context::{
    check_excerpt, check_text, checked_path, trusted_folder, unavailable,
};
use std::{ffi::OsStr, process::Command};
use terminal::{TerminalBuilder, TerminalMode, terminal_settings::TerminalSettings};

#[derive(PartialEq)]
pub(super) struct TerminalTarget {
    tree: gpui::EntityId,
    path: PathBuf,
}

impl TerminalTarget {
    pub(super) fn snapshot(project: &Entity<Project>, cx: &App) -> Option<Self> {
        let mut trees = project.read(cx).visible_worktrees(cx);
        let tree = trees.next()?;
        if trees.next().is_some() || tree.read(cx).is_single_file() {
            return None;
        }
        Some(Self {
            tree: tree.entity_id(),
            path: tree.read(cx).abs_path().to_path_buf(),
        })
    }

    fn capture(project: &Entity<Project>, cx: &mut App) -> Result<Self> {
        if let Some(reason) = project_restriction(project.read(cx), cx) {
            anyhow::bail!(reason);
        }
        let trusted = trusted_folder(project, cx)?;
        let target = Self::snapshot(project, cx).context(unavailable())?;
        anyhow::ensure!(
            target.tree == trusted.entity_id() && target.path.is_absolute(),
            unavailable()
        );
        Ok(target)
    }
}

impl AgentTerminal {
    fn checked_root(&self, project: &Entity<Project>, cx: &mut App) -> Result<PathBuf> {
        let target = self.target.as_ref().context(unavailable())?;
        anyhow::ensure!(
            self.exit_status.is_none() && TerminalTarget::capture(project, cx)? == *target,
            unavailable()
        );
        let terminal = self.view.read(cx).terminal().read(cx);
        let cwd = terminal.working_directory().context(unavailable())?;
        anyhow::ensure!(
            cwd == target.path
                || cwd
                    .canonicalize()
                    .is_ok_and(|cwd| target.path.canonicalize().is_ok_and(|root| root == cwd)),
            unavailable()
        );
        Ok(target.path.clone())
    }

    pub(super) fn validate_drop(
        &self,
        paths: &[PathBuf],
        project: &Entity<Project>,
        cx: &mut App,
    ) -> Result<()> {
        if self.provider.is_none() {
            return Ok(());
        }
        self.checked_root(project, cx)?;
        for path in paths {
            checked_path(project, path, cx)?;
            let text = path.to_str().context(unavailable())?;
            anyhow::ensure!(!text.chars().any(char::is_control), unavailable());
            check_text(text)?;
        }
        Ok(())
    }

    pub(super) fn checked_selection(
        &self,
        source: &AgentContextSource,
        selection: &AgentContextSelection,
        project: &Entity<Project>,
        cx: &mut App,
    ) -> Result<String> {
        if self.provider.is_none() {
            let cwd = self
                .view
                .read(cx)
                .terminal()
                .read(cx)
                .working_directory()
                .or_else(|| self.working_directory.clone());
            return Ok(format_selection_for_terminal(
                selection,
                project,
                cwd.as_deref(),
                cx,
            ));
        }
        let root = self.checked_root(project, cx)?;
        match selection {
            AgentContextSelection::Editor(ranges) => {
                for (buffer, range) in ranges {
                    let path = buffer.read(cx).project_path(cx).context(unavailable())?;
                    let absolute = project
                        .read(cx)
                        .absolute_path(&path, cx)
                        .context(unavailable())?;
                    anyhow::ensure!(checked_path(project, &absolute, cx)? == path, unavailable());
                    let snapshot = buffer.read(cx).snapshot();
                    check_excerpt(&snapshot, range.to_offset(&snapshot))?;
                }
            }
            AgentContextSelection::Terminal(_) => {
                let AgentContextSource::TerminalView(source) = source else {
                    anyhow::bail!(unavailable());
                };
                let source = source.upgrade().context(unavailable())?;
                let cwd = source
                    .read(cx)
                    .terminal()
                    .read(cx)
                    .working_directory()
                    .context(unavailable())?;
                anyhow::ensure!(cwd == root, unavailable());
            }
        }
        let text = format_selection_for_terminal(selection, project, Some(&root), cx);
        check_text(&text)?;
        let bracketed = self
            .view
            .read(cx)
            .terminal()
            .read(cx)
            .last_content()
            .mode
            .contains(terminal::Modes::BRACKETED_PASTE);
        anyhow::ensure!(
            text.len() <= 64 * 1024
                && !text.chars().any(|character| {
                    character.is_control() && !(bracketed && character == '\n')
                }),
            unavailable()
        );
        Ok(text)
    }
}

pub(super) fn launch_pty(
    command: Command,
    title: &str,
    project: &Entity<Project>,
    cx: &App,
) -> Result<(
    Task<Result<TerminalBuilder>>,
    async_channel::Receiver<Option<std::process::ExitStatus>>,
)> {
    anyhow::ensure!(
        !terminal::HeadlessTerminal::is_enabled(cx),
        ui::t("An interactive terminal is required.")
    );
    let settings = TerminalSettings::get_global(cx);
    let argument = |value: &OsStr| {
        value
            .to_str()
            .map(str::to_owned)
            .context(ui::t("The agent terminal path must be valid Unicode."))
    };
    let shell = task::Shell::WithArguments {
        program: argument(command.get_program())?,
        args: command
            .get_args()
            .map(argument)
            .collect::<Result<Vec<_>>>()?,
        title_override: Some(title.to_string()),
    };
    let mut env = HashMap::default();
    for (name, value) in command.get_envs() {
        if let Some(value) = value {
            env.insert(argument(name)?, argument(value)?);
        }
    }
    client::LocalProxy::apply_to_env(true, &mut env, cx);
    let (send, receive) = async_channel::bounded(1);
    let task = TerminalBuilder::new(
        Some(
            command
                .get_current_dir()
                .context(ui::t("Open a single project folder to use this agent."))?
                .to_path_buf(),
        ),
        TerminalMode::interactive_with_completion(send),
        shell,
        env,
        settings.cursor_shape,
        settings.alternate_scroll,
        settings.max_scroll_history_lines,
        settings.path_hyperlink_regexes.clone(),
        Duration::from_millis(settings.path_hyperlink_timeout_ms),
        false,
        project.entity_id().as_u64(),
        cx,
        Vec::new(),
        project.read(cx).path_style(cx),
    );
    Ok((task, receive))
}

impl AgentPanel {
    pub fn new_agent_terminal(
        &mut self,
        provider: NativeProvider,
        source: AgentThreadSource,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.start_agent_terminal(provider, false, source, window, cx);
    }

    pub(super) fn start_agent_terminal(
        &mut self,
        provider: NativeProvider,
        paired: bool,
        source: AgentThreadSource,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // One launch owns the panel until its PTY lands or the user leaves.
        // A second click during TerminalBuilder::new must not create a hidden CLI.
        if self.pending_terminal_spawn.is_some() {
            Self::show_deferred_toast(
                &self.workspace,
                ui::t("A terminal is already starting."),
                cx,
            );
            return;
        }
        if paired && !cfg!(any(target_os = "macos", target_os = "linux")) {
            return;
        }
        let target = match TerminalTarget::capture(&self.project, cx) {
            Ok(target) => target,
            Err(error) => {
                Self::show_deferred_toast(&self.workspace, error.to_string(), cx);
                return;
            }
        };
        let id = TerminalId::new();
        let expected_program = self
            .runtime_dependencies
            .as_ref()
            .and_then(|dependencies| dependencies.terminal_program(provider))
            .map(PathBuf::from);
        self.pending_terminal_spawn = Some(id);
        let workspace = self.workspace.clone();
        cx.spawn_in(window, async move |this, cx| {
            let root = target.path.clone();
            let result = async {
                let command = cx
                    .background_spawn(async move {
                        let command = provider.terminal_command(&root)?;
                        anyhow::ensure!(
                            expected_program
                                .is_none_or(|path| path.as_os_str() == command.get_program()),
                            ui::t("The CLI location changed. Open the agent terminal again.")
                        );
                        anyhow::Ok(command)
                    })
                    .await?;
                #[cfg(any(target_os = "macos", target_os = "linux"))]
                let (command, pairing) = cx
                    .background_spawn(async move {
                        let mut command = command;
                        let pairing = paired
                            .then(|| {
                                agent_servers::TerminalPairing::for_provider(provider, &mut command)
                            })
                            .transpose()?;
                        anyhow::Ok((command, pairing))
                    })
                    .await?;
                let (builder, exit) = this.update(cx, |panel, cx| {
                    anyhow::ensure!(
                        panel.pending_terminal_spawn == Some(id)
                            && TerminalTarget::capture(&panel.project, cx)? == target,
                        ui::t("The project changed. Open the agent terminal again.")
                    );
                    launch_pty(command, provider.brand(), &panel.project, cx)
                })??;
                let builder = builder.await.map_err(|mut error| {
                    // TerminalError normally renders every argument, including
                    // this PTY's private MCP endpoint.
                    if let Some(error) = error.downcast_mut::<terminal::TerminalError>() {
                        error.args = None;
                    }
                    error
                })?;
                this.update_in(cx, |panel, window, cx| {
                    anyhow::ensure!(
                        panel.pending_terminal_spawn == Some(id)
                            && TerminalTarget::capture(&panel.project, cx)? == target,
                        ui::t("The project changed. Open the agent terminal again.")
                    );
                    let terminal = cx.new(|cx| builder.subscribe(cx));
                    #[cfg(any(target_os = "macos", target_os = "linux"))]
                    let pairing = pairing
                        .map(|pairing| {
                            let label = pairing.label();
                            let owner = cx.weak_entity();
                            let lifetime = pairing.start(
                                &panel.project,
                                &target.path,
                                &terminal,
                                window,
                                cx,
                                move |cx| {
                                    owner
                                        .update(cx, |panel, cx| {
                                            if let Some(terminal) = panel.terminals.get_mut(&id) {
                                                terminal.pairing.take();
                                            }
                                            cx.notify();
                                        })
                                        .log_err();
                                },
                            )?;
                            anyhow::Ok((label, lifetime))
                        })
                        .transpose()?;
                    let view = cx.new(|cx| {
                        let mut view = TerminalView::new(
                            terminal,
                            panel.workspace.clone(),
                            panel.workspace_id,
                            panel.project.downgrade(),
                            window,
                            cx,
                        );
                        view.set_show_workspace_actions(false, cx);
                        view
                    });
                    panel.set_selected_agent_and_persist(Agent::NativeRuntime(provider), cx);
                    // Only the ordinary shell owns the restore-and-run-init path.
                    panel.set_last_created_entry_kind_from_user_action(
                        AgentPanelEntryKind::Thread,
                        cx,
                    );
                    panel.insert_terminal(
                        id,
                        Some(provider),
                        view,
                        Some(target.path),
                        None,
                        Some(provider.brand().into()),
                        None,
                        true,
                        true,
                        source,
                        window,
                        cx,
                    );
                    #[cfg(any(target_os = "macos", target_os = "linux"))]
                    if let Some(terminal) = panel.terminals.get_mut(&id) {
                        terminal.pairing = pairing;
                    }
                    anyhow::Ok(())
                })??;
                anyhow::Ok(exit)
            }
            .await;
            let exit = match result {
                Ok(exit) => exit,
                Err(error) => {
                    let current = this.update(cx, |panel, cx| {
                        if panel.pending_terminal_spawn != Some(id) {
                            return false;
                        }
                        panel.pending_terminal_spawn = None;
                        panel.check_dependencies(cx);
                        cx.notify();
                        true
                    })?;
                    if current {
                        workspace.update(cx, |workspace, cx| workspace.show_error(error, cx))?;
                    }
                    return anyhow::Ok(());
                }
            };
            if let Ok(status) = exit.recv().await {
                this.update(cx, |panel, cx| {
                    if let Some(terminal) = panel.terminals.get_mut(&id) {
                        terminal.pairing.take();
                        terminal.exit_status =
                            Some(match status.and_then(|status| status.code()) {
                                Some(code) => ui::t("Exited with code {code}")
                                    .replace("{code}", &code.to_string())
                                    .into(),
                                None => ui::t("Process exited").into(),
                            });
                        cx.emit(AgentPanelEvent::EntryChanged);
                        cx.notify();
                    }
                })
                .log_err();
            }
            Ok(())
        })
        .detach_and_log_err(cx);
    }
}
