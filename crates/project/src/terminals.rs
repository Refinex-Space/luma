use anyhow::{Context as _, Result};
use collections::HashMap;
use gpui::{App, AppContext as _, Context, Entity, Task, WeakEntity};

use futures::{FutureExt, future::Shared};
use itertools::Itertools as _;
use language::LanguageName;
use remote::{Interactive, RemoteClient};
use rpc::proto;
use settings::{Settings, SettingsLocation};
use std::{
    borrow::Cow,
    path::{Path, PathBuf},
    sync::{Arc, atomic::AtomicBool},
    time::Duration,
};
use task::{Shell, ShellBuilder, ShellKind, SpawnInTerminal};
use terminal::{
    Terminal, TerminalBuilder, TerminalMode, insert_zed_terminal_env,
    terminal_settings::TerminalSettings,
};
use util::{
    command::new_std_command, get_default_system_shell, get_system_shell, maybe, rel_path::RelPath,
};

use crate::{Project, ProjectPath, debugger::java::PreparedJavaApplication};

pub struct Terminals {
    pub(crate) local_handles: Vec<WeakEntity<terminal::Terminal>>,
}

impl Project {
    pub fn active_entry_directory(&self, cx: &App) -> Option<PathBuf> {
        let entry_id = self.active_entry()?;
        let worktree = self.worktree_for_entry(entry_id, cx)?;
        let worktree = worktree.read(cx);
        let entry = worktree.entry_for_id(entry_id)?;

        let absolute_path = worktree.absolutize(entry.path.as_ref());
        if entry.is_dir() {
            Some(absolute_path)
        } else {
            absolute_path.parent().map(|p| p.to_path_buf())
        }
    }

    pub fn active_project_directory(&self, cx: &App) -> Option<Arc<Path>> {
        self.active_entry()
            .and_then(|entry_id| self.worktree_for_entry(entry_id, cx))
            .into_iter()
            .chain(self.worktrees(cx))
            .find_map(|tree| tree.read(cx).root_dir())
    }

    pub fn first_project_directory(&self, cx: &App) -> Option<PathBuf> {
        let worktree = self.worktrees(cx).next()?;
        let worktree = worktree.read(cx);
        if worktree.root_entry()?.is_dir() {
            Some(worktree.abs_path().to_path_buf())
        } else {
            None
        }
    }

    fn check_java_binding(
        &self,
        task: &SpawnInTerminal,
        binding: &crate::java_runtime::JavaTaskBinding,
        cx: &mut App,
    ) -> Result<()> {
        anyhow::ensure!(
            self.java_task_binding(task, cx).as_ref() == Some(binding),
            "Java task configuration changed before launch. Try again."
        );
        let trusted = crate::trusted_worktrees::TrustedWorktrees::try_get_global(cx)
            .context("Java task requires a trusted local worktree")?;
        anyhow::ensure!(
            trusted.update(cx, |trust, cx| trust.can_trust(
                &self.worktree_store,
                binding.worktree,
                cx
            )),
            "Trust the project before running Java tasks"
        );

        Ok(())
    }

    pub fn create_terminal_task(
        &mut self,
        spawn_task: SpawnInTerminal,
        cx: &mut Context<Self>,
    ) -> Task<Result<Entity<Terminal>>> {
        self.create_guarded_terminal_task(spawn_task, Arc::default(), |_, _| Ok(()), cx)
    }

    pub fn create_java_application_terminal(
        &mut self,
        application: PreparedJavaApplication,
        revoked: Arc<AtomicBool>,
        check: impl Fn(&Project, &mut gpui::App) -> Result<()> + 'static,
        cx: &mut Context<Self>,
    ) -> Task<Result<Entity<Terminal>>> {
        let validate =
            move |project: &Project, application: &PreparedJavaApplication, cx: &mut gpui::App| {
                anyhow::ensure!(
                    project.is_local() && !project.is_shared() && !project.is_read_only(cx),
                    i18n::t("Open a trusted, unshared local worktree")
                );
                check(project, cx)?;
                application.check(project, cx)
            };
        if let Err(error) = validate(self, &application, cx) {
            return Task::ready(Err(error));
        }
        cx.spawn(async move |project, cx| {
            // A shell's directory environment or a cwd-based SDK lookup would
            // replace the module's validated JVM and could reintroduce JVM options.
            let command = application.command(cx).await?;
            let builder = project
                .update(cx, |project, cx| {
                    validate(project, &application, cx)?;
                    let settings = TerminalSettings::get(
                        Some(SettingsLocation {
                            worktree_id: application.tree(),
                            path: RelPath::empty(),
                        }),
                        cx,
                    );
                    anyhow::Ok(TerminalBuilder::direct_program(
                        command,
                        TerminalMode::guarded_task(application.task(), revoked),
                        settings,
                        cx.entity_id().as_u64(),
                        cx,
                    ))
                })??
                .await?;
            project.update(cx, |project, cx| {
                validate(project, &application, cx)?;
                Ok(project.register_task_terminal(builder, cx))
            })?
        })
    }

    pub fn create_guarded_terminal_task(
        &mut self,
        mut spawn_task: SpawnInTerminal,
        revoked: Arc<AtomicBool>,
        check: impl Fn(&Project, &mut gpui::App) -> Result<()> + 'static,
        cx: &mut Context<Self>,
    ) -> Task<Result<Entity<Terminal>>> {
        if let Err(error) = check(self, cx) {
            return Task::ready(Err(error));
        }
        let is_via_remote = self.remote_client.is_some();
        let java_binding = self.java_task_binding(&spawn_task, cx);

        let path: Option<Arc<Path>> = if let Some(cwd) = &spawn_task.cwd {
            if is_via_remote {
                Some(Arc::from(cwd.as_ref()))
            } else {
                let cwd = cwd.to_string_lossy();
                let tilde_substituted = shellexpand::tilde(&cwd);
                Some(Arc::from(Path::new(tilde_substituted.as_ref())))
            }
        } else {
            self.active_project_directory(cx)
        };

        let mut settings_location = None;
        if let Some(path) = path.as_ref()
            && let Some((worktree, _)) = self.find_worktree(path, cx)
        {
            settings_location = Some(SettingsLocation {
                worktree_id: worktree.read(cx).id(),
                path: RelPath::empty(),
            });
        }
        let settings = TerminalSettings::get(settings_location, cx).clone();
        let detect_venv = settings.detect_venv.as_option().is_some();

        let terminal_mode = TerminalMode::guarded_task(spawn_task.clone(), revoked);

        let local_path = if is_via_remote { None } else { path.clone() };
        let remote_client = self.remote_client.clone();
        let shell = match &remote_client {
            Some(remote_client) => remote_client
                .read(cx)
                .shell()
                .unwrap_or_else(get_default_system_shell),
            None => get_system_shell(),
        };
        let path_style = self.path_style(cx);
        let shell_kind = ShellKind::new(&shell, path_style.is_windows());

        // Resolving a directory environment can run a shell. For managed Java
        // tasks this must follow both the trust and real-directory checks.
        let env_task = java_binding.is_none().then(|| {
            self.resolve_directory_environment(&shell, path.clone(), remote_client.clone(), cx)
        });

        // Scope the toolchain lookup to the worktree the terminal is being
        // spawned in. Previously this iterated the active editor's worktree
        // and then every visible worktree, so a Python toolchain persisted
        // for worktree A would leak into a terminal opened in worktree B and
        // inject (e.g.) `conda activate base` into a shell that has no
        // business with conda.
        let project_path_contexts: Vec<ProjectPath> = path
            .as_ref()
            .and_then(|p| self.find_worktree(p, cx))
            .map(|(worktree, relative_path)| ProjectPath {
                worktree_id: worktree.read(cx).id(),
                path: relative_path,
            })
            .into_iter()
            .collect();
        let toolchains = project_path_contexts
            .into_iter()
            .filter(|_| detect_venv && java_binding.is_none())
            .map(|p| self.active_toolchain(p, LanguageName::new_static("Python"), cx))
            .collect::<Vec<_>>();
        let lang_registry = self.languages.clone();
        cx.spawn(async move |project, cx| {
            let env_task = match (env_task, &java_binding) {
                (Some(task), _) => task,
                (None, Some(binding)) => {
                    project.update(cx, |project, cx| {
                        project.check_java_binding(&spawn_task, binding, cx)
                    })??;
                    let to_validate = binding.clone();
                    cx.background_spawn(async move { to_validate.validated() })
                        .await?;
                    project.update(cx, |project, cx| {
                        project.check_java_binding(&spawn_task, binding, cx)?;
                        anyhow::Ok(project.resolve_directory_environment(
                            &shell,
                            path.clone(),
                            None,
                            cx,
                        ))
                    })??
                }
                (None, None) => anyhow::bail!("Java task lost its configuration"),
            };
            let mut env = env_task.await.unwrap_or_default();
            env.extend(settings.env);

            let activation_script = maybe!(async {
                for toolchain in toolchains {
                    let Some(toolchain) = toolchain.await else {
                        continue;
                    };
                    let language = lang_registry
                        .language_for_name(&toolchain.language_name.0)
                        .await
                        .ok();
                    let lister = language?.toolchain_lister()?;
                    let future =
                        cx.update(|cx| lister.activation_script(&toolchain, shell_kind, cx));
                    return Some(future.await);
                }
                None
            })
            .await
            .unwrap_or_default();

            let java = if let Some(binding) = java_binding {
                Some(
                    cx.background_spawn(async move {
                        let jdk = binding.validated()?;
                        anyhow::Ok((binding, jdk))
                    })
                    .await?,
                )
            } else {
                None
            };
            let builder = project
                .update(cx, |project, cx| {
                    check(project, cx)?;
                    if let Some((binding, jdk)) = java {
                        project.check_java_binding(&spawn_task, &binding, cx)?;
                        binding.apply(&jdk, &mut spawn_task, &mut env)?;
                    }
                    let format_to_run = |spawn_task: &SpawnInTerminal| {
                        format_task_for_activation(
                            spawn_task,
                            shell_kind,
                            &shell,
                            path_style.is_windows(),
                        )
                    };

                    let (shell, env) = {
                        let to_run =
                            (!activation_script.is_empty()).then(|| format_to_run(&spawn_task));
                        env.extend(spawn_task.env);
                        client::LocalProxy::apply_to_env(!is_via_remote, &mut env, cx);
                        match remote_client {
                            Some(remote_client) => match activation_script.clone() {
                                activation_script if !activation_script.is_empty() => {
                                    let separator = shell_kind.sequential_commands_separator();
                                    let activation_script =
                                        activation_script.join(&format!("{separator} "));
                                    let to_run = to_run.expect("activation command was formatted");

                                    let arg = format!("{activation_script}{separator} {to_run}");
                                    let args = shell_kind.args_for_shell(true, arg);
                                    let shell = remote_client
                                        .read(cx)
                                        .shell()
                                        .unwrap_or_else(get_default_system_shell);

                                    create_remote_shell(
                                        Some((&shell, &args)),
                                        env,
                                        path,
                                        remote_client,
                                        cx,
                                    )?
                                }
                                _ => create_remote_shell(
                                    spawn_task
                                        .command
                                        .as_ref()
                                        .map(|command| (command, &spawn_task.args)),
                                    env,
                                    path,
                                    remote_client,
                                    cx,
                                )?,
                            },
                            None => match activation_script.clone() {
                                activation_script if !activation_script.is_empty() => {
                                    let separator = shell_kind.sequential_commands_separator();
                                    let activation_script =
                                        activation_script.join(&format!("{separator} "));
                                    let to_run = to_run.expect("activation command was formatted");

                                    let arg = format!("{activation_script}{separator} {to_run}");
                                    let args = shell_kind.args_for_shell(true, arg);

                                    (
                                        Shell::WithArguments {
                                            program: shell,
                                            args,
                                            title_override: None,
                                        },
                                        env,
                                    )
                                }
                                _ => (
                                    if let Some(program) = spawn_task.command {
                                        Shell::WithArguments {
                                            program,
                                            args: spawn_task.args,
                                            title_override: None,
                                        }
                                    } else {
                                        Shell::System
                                    },
                                    env,
                                ),
                            },
                        }
                    };
                    anyhow::Ok(TerminalBuilder::new(
                        local_path.map(|path| path.to_path_buf()),
                        terminal_mode,
                        shell,
                        env,
                        settings.cursor_shape,
                        settings.alternate_scroll,
                        settings.max_scroll_history_lines,
                        settings.path_hyperlink_regexes,
                        Duration::from_millis(settings.path_hyperlink_timeout_ms),
                        is_via_remote,
                        cx.entity_id().as_u64(),
                        cx,
                        activation_script,
                        path_style,
                    ))
                })??
                .await?;
            project.update(cx, move |this, cx| {
                // A rejected builder still owns its new child. Dropping it here
                // tears down that launch before a terminal is exposed to the UI.
                check(this, cx)?;
                anyhow::Ok(this.register_task_terminal(builder, cx))
            })?
        })
    }

    fn register_task_terminal(
        &mut self,
        builder: TerminalBuilder,
        cx: &mut Context<Self>,
    ) -> Entity<Terminal> {
        let terminal = cx.new(|cx| builder.subscribe(cx));
        self.terminals.local_handles.push(terminal.downgrade());
        let id = terminal.entity_id();
        cx.observe_release(&terminal, move |project, _, cx| {
            let handles = &mut project.terminals.local_handles;
            if let Some(index) = handles
                .iter()
                .position(|terminal| terminal.entity_id() == id)
            {
                handles.remove(index);
                cx.notify();
            }
        })
        .detach();
        terminal
    }

    pub fn create_terminal_shell(
        &mut self,
        cwd: Option<PathBuf>,
        cx: &mut Context<Self>,
    ) -> Task<Result<Entity<Terminal>>> {
        self.create_terminal_shell_internal(cwd, false, cx)
    }

    /// Creates a local terminal even if the project is remote.
    /// In remote projects: opens in Zed's launch directory (bypasses SSH).
    /// In local projects: opens in the project directory (same as regular terminals).
    pub fn create_local_terminal(
        &mut self,
        cx: &mut Context<Self>,
    ) -> Task<Result<Entity<Terminal>>> {
        let working_directory = if self.remote_client.is_some() {
            // Remote project: don't use remote paths, let shell use Zed's cwd
            None
        } else {
            // Local project: use project directory like normal terminals
            self.active_project_directory(cx).map(|p| p.to_path_buf())
        };
        self.create_terminal_shell_internal(working_directory, true, cx)
    }

    /// Internal method for creating terminal shells.
    /// If force_local is true, creates a local terminal even if the project has a remote client.
    /// This allows "breaking out" to a local shell in remote projects.
    fn create_terminal_shell_internal(
        &mut self,
        cwd: Option<PathBuf>,
        force_local: bool,
        cx: &mut Context<Self>,
    ) -> Task<Result<Entity<Terminal>>> {
        let path = cwd.map(|p| Arc::from(&*p));
        let is_via_remote = !force_local && self.remote_client.is_some();

        let mut settings_location = None;
        if let Some(path) = path.as_ref()
            && let Some((worktree, _)) = self.find_worktree(path, cx)
        {
            settings_location = Some(SettingsLocation {
                worktree_id: worktree.read(cx).id(),
                path: RelPath::empty(),
            });
        }
        let settings = TerminalSettings::get(settings_location, cx).clone();
        let detect_venv = settings.detect_venv.as_option().is_some();
        let local_path = if is_via_remote { None } else { path.clone() };

        // See create_terminal_task: scope the toolchain lookup to the
        // worktree the terminal is opened in, not the active editor's
        // worktree or other visible worktrees.
        let project_path_contexts: Vec<ProjectPath> = path
            .as_ref()
            .and_then(|p| self.find_worktree(p, cx))
            .map(|(worktree, relative_path)| ProjectPath {
                worktree_id: worktree.read(cx).id(),
                path: relative_path,
            })
            .into_iter()
            .collect();
        let toolchains = project_path_contexts
            .into_iter()
            .filter(|_| detect_venv)
            .map(|p| self.active_toolchain(p, LanguageName::new_static("Python"), cx))
            .collect::<Vec<_>>();
        let remote_client = if force_local {
            None
        } else {
            self.remote_client.clone()
        };
        let remote_shell_request = remote_client.as_ref().map(|remote_client| {
            remote_client
                .read(cx)
                .proto_client()
                .request(proto::GetTerminalShell {
                    project_id: proto::REMOTE_SERVER_PROJECT_ID,
                    worktree_id: settings_location
                        .map(|settings_location| settings_location.worktree_id.to_proto()),
                })
        });
        let shell = match &remote_client {
            Some(remote_client) => remote_client
                .read(cx)
                .shell()
                .unwrap_or_else(get_default_system_shell),
            None => settings.shell.program(),
        };
        let env_shell = match &remote_client {
            Some(_) => shell.clone(),
            None => get_system_shell(),
        };

        let path_style = self.path_style(cx);

        // Prepare a task for resolving the environment
        let env_task =
            self.resolve_directory_environment(&env_shell, path.clone(), remote_client.clone(), cx);

        let lang_registry = self.languages.clone();
        cx.spawn(async move |project, cx| {
            let remote_shell = if let Some(remote_shell_request) = remote_shell_request {
                let response = remote_shell_request
                    .await
                    .context("failed to get terminal shell settings from remote server")?;
                let shell = response
                    .shell
                    .context("remote server returned no terminal shell")?;
                let shell = task::shell_from_proto(shell)
                    .context("remote server returned an invalid terminal shell")?;
                log::debug!(
                    "create_terminal_shell_internal: using remote terminal shell setting: {shell:?}"
                );
                Some(shell)
            } else {
                None
            };
            let shell_program = remote_shell.as_ref().map(Shell::program).unwrap_or(shell);
            let shell_kind = ShellKind::new(&shell_program, path_style.is_windows());
            let mut env = env_task.await.unwrap_or_default();
            env.extend(settings.env);

            let activation_script = maybe!(async {
                for toolchain in toolchains {
                    let Some(toolchain) = toolchain.await else {
                        continue;
                    };
                    let language = lang_registry
                        .language_for_name(&toolchain.language_name.0)
                        .await
                        .ok();
                    let lister = language?.toolchain_lister()?;
                    let future =
                        cx.update(|cx| lister.activation_script(&toolchain, shell_kind, cx));
                    return Some(future.await);
                }
                None
            })
            .await
            .unwrap_or_default();

            let builder = project
                .update(cx, move |_, cx| {
                    let (shell, env) = {
                        match remote_client {
                            Some(remote_client) => {
                                let empty_args = Vec::new();
                                let spawn_command = match remote_shell.as_ref() {
                                    Some(Shell::System) | None => None,
                                    Some(Shell::Program(program)) => Some((program, &empty_args)),
                                    Some(Shell::WithArguments { program, args, .. }) => {
                                        Some((program, args))
                                    }
                                };
                                create_remote_shell(spawn_command, env, path, remote_client, cx)?
                            }
                            None => {
                                client::LocalProxy::apply_to_env(true, &mut env, cx);
                                (settings.shell, env)
                            }
                        }
                    };
                    anyhow::Ok(TerminalBuilder::new(
                        local_path.map(|path| path.to_path_buf()),
                        TerminalMode::interactive(),
                        shell,
                        env,
                        settings.cursor_shape,
                        settings.alternate_scroll,
                        settings.max_scroll_history_lines,
                        settings.path_hyperlink_regexes,
                        Duration::from_millis(settings.path_hyperlink_timeout_ms),
                        is_via_remote,
                        cx.entity_id().as_u64(),
                        cx,
                        activation_script,
                        path_style,
                    ))
                })??
                .await?;
            project.update(cx, move |this, cx| {
                let terminal_handle = cx.new(|cx| builder.subscribe(cx));

                this.terminals
                    .local_handles
                    .push(terminal_handle.downgrade());

                let id = terminal_handle.entity_id();
                cx.observe_release(&terminal_handle, move |project, _terminal, cx| {
                    let handles = &mut project.terminals.local_handles;

                    if let Some(index) = handles
                        .iter()
                        .position(|terminal| terminal.entity_id() == id)
                    {
                        handles.remove(index);
                        cx.notify();
                    }
                })
                .detach();

                terminal_handle
            })
        })
    }

    pub fn clone_terminal(
        &mut self,
        terminal: &Entity<Terminal>,
        cx: &mut Context<'_, Project>,
        cwd: Option<PathBuf>,
    ) -> Task<Result<Entity<Terminal>>> {
        // We cannot clone the task's terminal, as it will effectively re-spawn the task, which might not be desirable.
        // For now, create a new shell instead.
        if terminal.read(cx).task().is_some() {
            return self.create_terminal_shell(cwd, cx);
        }
        let local_path = if self.is_via_remote_server() {
            None
        } else {
            cwd
        };

        let builder = terminal.read(cx).clone_builder(cx, local_path);
        cx.spawn(async |project, cx| {
            let terminal = builder.await?;
            project.update(cx, |project, cx| {
                let terminal_handle = cx.new(|cx| terminal.subscribe(cx));

                project
                    .terminals
                    .local_handles
                    .push(terminal_handle.downgrade());

                let id = terminal_handle.entity_id();
                cx.observe_release(&terminal_handle, move |project, _terminal, cx| {
                    let handles = &mut project.terminals.local_handles;

                    if let Some(index) = handles
                        .iter()
                        .position(|terminal| terminal.entity_id() == id)
                    {
                        handles.remove(index);
                        cx.notify();
                    }
                })
                .detach();

                terminal_handle
            })
        })
    }

    pub fn terminal_settings<'a>(
        &'a self,
        path: &'a Option<PathBuf>,
        cx: &'a App,
    ) -> &'a TerminalSettings {
        let mut settings_location = None;
        if let Some(path) = path.as_ref()
            && let Some((worktree, _)) = self.find_worktree(path, cx)
        {
            settings_location = Some(SettingsLocation {
                worktree_id: worktree.read(cx).id(),
                path: RelPath::empty(),
            });
        }
        TerminalSettings::get(settings_location, cx)
    }

    pub fn exec_in_shell(
        &self,
        command: String,
        cx: &mut Context<Self>,
    ) -> Task<Result<smol::process::Command>> {
        let path = self.first_project_directory(cx);
        let remote_client = self.remote_client.clone();
        let settings = self.terminal_settings(&path, cx).clone();
        let shell = remote_client
            .as_ref()
            .and_then(|remote_client| remote_client.read(cx).shell())
            .map(Shell::Program)
            .unwrap_or(Shell::System);
        let is_windows = self.path_style(cx).is_windows();
        let builder = ShellBuilder::new(&shell, is_windows).non_interactive();
        let (command, args) = builder.build(Some(command), &Vec::new());

        let env_task = self.resolve_directory_environment(
            &shell.program(),
            path.as_ref().map(|p| Arc::from(&**p)),
            remote_client.clone(),
            cx,
        );

        cx.spawn(async move |project, cx| {
            let mut env = env_task.await.unwrap_or_default();
            env.extend(settings.env);

            project.update(cx, move |_, cx| {
                match remote_client {
                    Some(remote_client) => {
                        let command_template = remote_client.read(cx).build_command(
                            Some(command),
                            &args,
                            &env,
                            None,
                            None,
                            Interactive::No,
                        )?;
                        let mut command = new_std_command(command_template.program);
                        command.args(command_template.args);
                        command.envs(command_template.env);
                        Ok(command)
                    }
                    None => {
                        client::LocalProxy::apply_to_env(true, &mut env, cx);
                        let mut command = new_std_command(command);
                        command.args(args);
                        command.envs(env);
                        if let Some(path) = path {
                            command.current_dir(path);
                        }
                        Ok(command)
                    }
                }
                .map(|mut process| {
                    util::set_pre_exec_to_start_new_session(&mut process);
                    smol::process::Command::from(process)
                })
            })?
        })
    }

    fn resolve_directory_environment(
        &self,
        shell: &str,
        path: Option<Arc<Path>>,
        remote_client: Option<Entity<RemoteClient>>,
        cx: &mut App,
    ) -> Shared<Task<Option<HashMap<String, String>>>> {
        if let Some(path) = &path {
            let shell = Shell::Program(shell.to_string());
            self.environment
                .update(cx, |project_env, cx| match &remote_client {
                    Some(remote_client) => project_env.remote_directory_environment(
                        &shell,
                        path.clone(),
                        remote_client.clone(),
                        cx,
                    ),
                    None => project_env.local_directory_environment(&shell, path.clone(), cx),
                })
        } else {
            Task::ready(None).shared()
        }
    }
}

fn create_remote_shell(
    spawn_command: Option<(&String, &Vec<String>)>,
    mut env: HashMap<String, String>,
    working_directory: Option<Arc<Path>>,
    remote_client: Entity<RemoteClient>,
    cx: &mut App,
) -> Result<(Shell, HashMap<String, String>)> {
    insert_zed_terminal_env(&mut env, &release_channel::AppVersion::global(cx));

    let (program, args) = match spawn_command {
        Some((program, args)) => (Some(program.clone()), args),
        None => (None, &Vec::new()),
    };

    let command = remote_client.read(cx).build_command(
        program,
        args.as_slice(),
        &env,
        working_directory.map(|path| path.display().to_string()),
        None,
        Interactive::Yes,
    )?;

    log::debug!("Connecting to a remote server: {:?}", command.program);
    let host = remote_client.read(cx).connection_options().display_name();

    Ok((
        Shell::WithArguments {
            program: command.program,
            args: command.args,
            title_override: Some(format!("{} — Terminal", host)),
        },
        command.env,
    ))
}

fn format_task_for_activation(
    spawn_task: &SpawnInTerminal,
    shell_kind: ShellKind,
    shell: &str,
    is_windows: bool,
) -> String {
    if let Some(command) = &spawn_task.command {
        let command = shell_kind.prepend_command_prefix(command);
        let command = shell_kind.try_quote_prefix_aware(&command);
        let args = spawn_task
            .args
            .iter()
            .enumerate()
            .filter_map(|(index, arg)| {
                quote_prepared_task_arg_for_activation(
                    spawn_task, shell_kind, arg, index, is_windows,
                )
            });

        command.into_iter().chain(args).join(" ")
    } else {
        // todo: this breaks for remotes to windows
        format!("exec {shell} -l")
    }
}

fn quote_prepared_task_arg_for_activation<'a>(
    spawn_task: &SpawnInTerminal,
    shell_kind: ShellKind,
    arg: &'a str,
    index: usize,
    is_windows: bool,
) -> Option<Cow<'a, str>> {
    if spawn_task.shell.shell_kind(is_windows) == ShellKind::Cmd
        && index >= 2
        && spawn_task
            .args
            .get(index - 2)
            .is_some_and(|arg| arg.eq_ignore_ascii_case("/S"))
        && spawn_task
            .args
            .get(index - 1)
            .is_some_and(|arg| arg.eq_ignore_ascii_case("/C"))
    {
        // The /C argument is already a cmd command string from prepare_task_for_spawn.
        // Quoting it again for venv activation makes cmd see the quotes as literals.
        return quote_cmd_command_arg_for_outer_shell(arg, shell_kind).map(Cow::Owned);
    }

    shell_kind.try_quote(arg)
}

fn quote_cmd_command_arg_for_outer_shell(arg: &str, shell_kind: ShellKind) -> Option<String> {
    match shell_kind {
        ShellKind::PowerShell | ShellKind::Pwsh => Some(format!("'{}'", arg.replace('\'', "''"))),
        ShellKind::Cmd => Some(arg.to_string()),
        ShellKind::Posix
        | ShellKind::Csh
        | ShellKind::Tcsh
        | ShellKind::Fish
        | ShellKind::Nushell
        | ShellKind::Rc
        | ShellKind::Xonsh
        | ShellKind::Elvish => shell_kind.try_quote(arg).map(Cow::into_owned),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::TestAppContext;
    use pretty_assertions::assert_eq;

    #[gpui::test]
    async fn task_launch_rechecks_access_after_environment_lookup(cx: &mut TestAppContext) {
        let root = Path::new(util::path!("/guarded-task"));
        let fs = fs::FakeFs::new(cx.executor());
        fs.insert_tree(root, serde_json::json!({})).await;
        cx.update(|cx| {
            let store = settings::SettingsStore::test(cx);
            cx.set_global(store);
        });
        let project = Project::test(fs, [root], cx).await;
        let checks = std::rc::Rc::new(std::cell::Cell::new(0));
        let launch = project.update(cx, |project, cx| {
            let checks = checks.clone();
            project.create_guarded_terminal_task(
                SpawnInTerminal {
                    command: Some("echo".into()),
                    cwd: Some(root.to_owned()),
                    ..Default::default()
                },
                Arc::default(),
                move |_, _| {
                    checks.set(checks.get() + 1);
                    if checks.get() == 1 {
                        Ok(())
                    } else {
                        anyhow::bail!("launch revoked")
                    }
                },
                cx,
            )
        });
        let error = launch.await.err().expect("must not create a terminal");
        assert_eq!(error.to_string(), "launch revoked");
        assert_eq!(checks.get(), 2);
    }

    #[gpui::test]
    async fn java_runtime_tasks_are_scoped_and_recheck_trust(cx: &mut TestAppContext) {
        use crate::trusted_worktrees::{self, PathTrust, TrustedWorktrees};
        use settings::{JdkSettingsContent, SettingsStore};
        let root = Path::new(util::path!("/jdk-worktree"));
        let other = Path::new(util::path!("/jdk-neighbor"));
        let home = std::env::temp_dir().join("test jdk");
        let mut config = JdkSettingsContent::default();
        config
            .assign(
                root,
                Some(&root.join("module")),
                "module",
                None,
                Some(&home),
            )
            .expect("local binding");
        let fs = fs::FakeFs::new(cx.executor());
        fs.insert_tree(root, serde_json::json!({"module":{}})).await;
        fs.insert_tree(other, serde_json::json!({"module":{}}))
            .await;
        cx.update(|cx| {
            let mut store = SettingsStore::test(cx);
            store
                .set_user_settings(&serde_json::json!({"jdk":config}).to_string(), cx)
                .result()
                .expect("JDK settings");
            cx.set_global(store);
            trusted_worktrees::init(Default::default(), cx);
        });
        let project = Project::test_with_worktree_trust(fs, [root, other], cx).await;
        let task = SpawnInTerminal {
            command: Some("java".to_owned()),
            cwd: Some(root.join("module")),
            full_label: "App".to_owned(),
            ..Default::default()
        };
        let binding = project
            .read_with(cx, |project, cx| project.java_task_binding(&task, cx))
            .expect("project SDK");
        assert_eq!(binding.selection.home.as_deref(), Some(home.as_path()));
        for (command, cwd) in [
            ("java", other.join("module")),
            ("java -jar test.jar", root.join("module")),
            ("echo", root.join("module")),
        ] {
            let unrelated = SpawnInTerminal {
                command: Some(command.to_owned()),
                cwd: Some(cwd),
                ..task.clone()
            };
            assert!(
                !project.read_with(cx, |project, cx| project.manages_java_task(&unrelated, cx))
            );
        }
        assert!(
            project
                .update(cx, |project, cx| project
                    .check_java_binding(&task, &binding, cx))
                .is_err()
        );
        let store = project.read_with(cx, |project, _| project.worktree_store());
        let trust = cx.update(|cx| TrustedWorktrees::try_get_global(cx).expect("trust store"));
        let paths = collections::HashSet::from_iter([PathTrust::Worktree(binding.worktree)]);
        trust.update(cx, |trust, cx| trust.trust(&store, paths.clone(), cx));
        assert!(
            project
                .update(cx, |project, cx| project
                    .check_java_binding(&task, &binding, cx))
                .is_ok()
        );
        trust.update(cx, |trust, cx| trust.restrict(store.downgrade(), paths, cx));
        assert!(
            project
                .update(cx, |project, cx| project
                    .check_java_binding(&task, &binding, cx))
                .is_err()
        );
    }

    fn prepared_cmd_task(command_arg: &str) -> SpawnInTerminal {
        SpawnInTerminal {
            command: Some("cmd.exe".to_string()),
            args: vec!["/S".to_string(), "/C".to_string(), command_arg.to_string()],
            shell: Shell::Program("cmd.exe".to_string()),
            ..SpawnInTerminal::default()
        }
    }

    #[test]
    fn formats_prepared_cmd_task_for_powershell_activation() {
        let task = prepared_cmd_task("\"echo Hi there\"");

        assert_eq!(
            format_task_for_activation(&task, ShellKind::PowerShell, "powershell.exe", true),
            "&cmd.exe /S /C '\"echo Hi there\"'"
        );
    }

    #[test]
    fn formats_prepared_cmd_task_for_cmd_activation() {
        let task = prepared_cmd_task("\"echo Hi there\"");

        assert_eq!(
            format_task_for_activation(&task, ShellKind::Cmd, "cmd.exe", true),
            "cmd.exe /S /C \"echo Hi there\""
        );
    }

    #[test]
    fn formats_prepared_cmd_task_with_shell_args_for_activation() {
        let task = SpawnInTerminal {
            command: Some("cmd.exe".to_string()),
            args: vec![
                "/D".to_string(),
                "/S".to_string(),
                "/C".to_string(),
                "\"echo Hi there\"".to_string(),
            ],
            shell: Shell::WithArguments {
                program: "cmd.exe".to_string(),
                args: vec!["/D".to_string()],
                title_override: None,
            },
            ..SpawnInTerminal::default()
        };

        assert_eq!(
            format_task_for_activation(&task, ShellKind::PowerShell, "powershell.exe", true),
            "&cmd.exe /D /S /C '\"echo Hi there\"'"
        );
    }

    #[test]
    fn formats_prepared_cmd_task_with_single_quote_for_powershell_activation() {
        let task = prepared_cmd_task("\"echo It's fine\"");

        assert_eq!(
            format_task_for_activation(&task, ShellKind::PowerShell, "powershell.exe", true),
            "&cmd.exe /S /C '\"echo It''s fine\"'"
        );
    }

    #[test]
    fn formats_non_cmd_task_for_activation() {
        let task = SpawnInTerminal {
            command: Some("cargo".to_string()),
            args: vec!["test".to_string(), "some test".to_string()],
            shell: Shell::System,
            ..SpawnInTerminal::default()
        };

        assert_eq!(
            format_task_for_activation(&task, ShellKind::PowerShell, "powershell.exe", true),
            "&cargo test 'some test'"
        );
    }

    async fn init_remote_client(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) -> Entity<RemoteClient> {
        cx.update(|cx| {
            release_channel::init(semver::Version::new(0, 0, 0), cx);
        });
        server_cx.update(|cx| {
            release_channel::init(semver::Version::new(0, 0, 0), cx);
        });

        let (opts, server_session, connect_guard) = RemoteClient::fake_server(cx, server_cx);
        let ping_handler = server_cx.new(|_| ());
        server_session.add_request_handler::<proto::Ping, _, _, _>(
            ping_handler.downgrade(),
            |_entity, _envelope, _cx| async { Ok(proto::Ack {}) },
        );
        drop(connect_guard);

        RemoteClient::connect_mock(opts, cx).await
    }

    #[gpui::test]
    async fn remote_exec_in_shell_uses_non_interactive_command(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) {
        let remote_client = init_remote_client(cx, server_cx).await;
        let project = cx.update(|cx| {
            let settings_store = settings::SettingsStore::test(cx);
            cx.set_global(settings_store);
            cx.set_global(client::LocalProxy {
                https: Some("http://proxy.test:8080".parse().expect("test proxy")),
                ..Default::default()
            });
            let client = client::Client::new(
                Arc::new(clock::FakeSystemClock::new()),
                http_client::FakeHttpClient::with_404_response(),
                cx,
            );
            let user_store = cx.new(|cx| client::UserStore::new(client.clone(), cx));
            Project::remote(
                remote_client,
                client,
                cx.new(|_| managed_resources::ManagedResourceStore::default()),
                user_store,
                Arc::new(language::LanguageRegistry::test(
                    cx.background_executor().clone(),
                )),
                fs::FakeFs::new(cx.background_executor().clone()),
                false,
                cx,
            )
        });

        let exec_command = project
            .update(cx, |project, cx| {
                project.exec_in_shell("echo hello".to_string(), cx)
            })
            .await
            .unwrap();
        assert_eq!(exec_command.get_program(), "mock");
        assert!(
            !exec_command.get_envs().any(|(_, value)| {
                value.is_some_and(|value| value == "http://proxy.test:8080/")
            })
        );
        assert_eq!(
            exec_command
                .get_args()
                .map(|arg| arg.to_string_lossy().into_owned())
                .collect::<Vec<_>>(),
            vec!["-T", "sh", "-c", "echo hello"],
        );
    }

    #[gpui::test]
    async fn remote_terminal_launch_uses_interactive_command(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) {
        let remote_client = init_remote_client(cx, server_cx).await;

        let (expected_title, (terminal_shell, _)) = cx.update(|cx| {
            let title = format!(
                "{} — Terminal",
                remote_client.read(cx).connection_options().display_name()
            );
            let shell = create_remote_shell(
                None,
                HashMap::default(),
                Some(Arc::from(Path::new("/work"))),
                remote_client,
                cx,
            )
            .unwrap();
            (title, shell)
        });
        assert_eq!(
            terminal_shell,
            Shell::WithArguments {
                program: "mock".to_string(),
                args: vec!["-t".to_string(), "sh".to_string()],
                title_override: Some(expected_title),
            },
        );
    }
}
