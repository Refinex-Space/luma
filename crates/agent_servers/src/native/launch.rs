use super::{NativeProvider, domain::SessionInfo, runtime::Driver};
use anyhow::{Context as _, Result, anyhow, ensure};
use gpui::{App, AppContext as _, AsyncApp, Entity, EntityId, Subscription, WeakEntity};
use managed_resources::{ExecutionBillRoot, ManagedResourceStore, ResourceExecutionBill};
use project::{
    Project,
    trusted_worktrees::{TrustedWorktrees, TrustedWorktreesEvent},
};
use smol::lock::Mutex;
use std::{
    env,
    io::Write,
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};
use util::path_list::PathList;

pub(super) struct Trust {
    project: WeakEntity<Project>,
    root: PathBuf,
    tree: EntityId,
    pub revoked: async_channel::Receiver<()>,
    _subscriptions: [Subscription; 2],
}

impl Trust {
    pub fn new(project: &Entity<Project>, dirs: &PathList, cx: &mut App) -> Result<Self> {
        let [root] = dirs.paths() else {
            anyhow::bail!("Open one trusted project folder to run a native agent")
        };
        let tree = verify(project, root, cx)?;
        let trusted =
            TrustedWorktrees::try_get_global(cx).context("Workspace trust is unavailable")?;
        let store = project.read(cx).worktree_store().downgrade();
        let (stop, revoked) = async_channel::bounded::<()>(1);
        let restriction = cx.subscribe(&trusted, {
            let stop = stop.clone();
            move |_, event, _| {
                if let TrustedWorktreesEvent::Restricted(target, _) = event
                    && *target == store
                {
                    stop.close();
                }
            }
        });
        let changed = cx.subscribe(project, move |_, event, _| {
            if matches!(
                event,
                project::Event::RemoteIdChanged(Some(_))
                    | project::Event::WorktreeRemoved(_)
                    | project::Event::WorktreePathsChanged { .. }
            ) {
                stop.close();
            }
        });
        Ok(Self {
            project: project.downgrade(),
            root: root.clone(),
            tree,
            revoked,
            _subscriptions: [restriction, changed],
        })
    }

    pub fn check(&self, cx: &mut App) -> Result<()> {
        let project = self.project.upgrade().context("Project was closed")?;
        ensure!(
            !self.revoked.is_closed() && verify(&project, &self.root, cx)? == self.tree,
            "Project access was revoked"
        );
        Ok(())
    }
}

fn verify(project: &Entity<Project>, root: &Path, cx: &mut App) -> Result<EntityId> {
    let trusted = TrustedWorktrees::try_get_global(cx).context("Workspace trust is unavailable")?;
    let project = project.read(cx);
    ensure!(
        project.is_local() && !project.is_shared() && root.is_absolute(),
        "Native agents require a local, unshared project"
    );
    let tree = project
        .visible_worktrees(cx)
        .find(|tree| {
            let tree = tree.read(cx);
            !tree.is_single_file() && tree.abs_path().as_ref() == root
        })
        .context("Native agents require a visible project folder")?;
    let store = project.worktree_store();
    let id = tree.read(cx).id();
    ensure!(
        trusted.update(cx, |trusted, cx| trusted.can_trust(&store, id, cx)),
        "Trust this project before opening a native agent"
    );
    Ok(tree.entity_id())
}

pub(super) struct Launch {
    pub executor: gpui::BackgroundExecutor,
    pub command: Command,
    pub cwd: PathBuf,
    pub executable: Option<PathBuf>,
    pub module: Option<tempfile::NamedTempFile>,
}

pub(super) async fn open(
    provider: NativeProvider,
    project: &Entity<Project>,
    trust: &Trust,
    session: Option<String>,
    fork: bool,
    version: String,
    cx: &mut AsyncApp,
) -> Result<(Driver, SessionInfo)> {
    let revoked = trust.revoked.clone();
    smol::future::or(async {
        let root = trust.root.clone();
        let cwd = cx.background_spawn(async move { smol::fs::canonicalize(root).await }).await?;
        let sdk = match provider {
            NativeProvider::Codex => None,
            NativeProvider::Claude | NativeProvider::OpenCode => {
                if provider == NativeProvider::Claude {
                    ensure!(env::var_os("ANTHROPIC_API_KEY").is_some_and(|value| !value.is_empty()), "Claude Agent SDK requires ANTHROPIC_API_KEY. Claude subscriptions are not used.");
                }
                Some(prepare_sdk(provider, project, &cwd, cx).await?)
            }
        };
        cx.update(|cx| trust.check(cx))?;
        let revoked = trust.revoked.clone();
        let executor = cx.background_executor().clone();
        cx.background_spawn(async move {
            let launch = prepare(provider, cwd, sdk, executor.clone())?;
            ensure!(!revoked.is_closed(), "Project access was revoked");
            smol::future::or(Driver::open(provider, launch, session, fork, version), async {
                executor.timer(Duration::from_secs(60)).await;
                Err(anyhow!("Timed out starting native runtime"))
            }).await
        }).await
    }, async move {
        revoked.recv().await.ok();
        Err(anyhow!("Project access was revoked"))
    }).await
}

struct Sdk {
    node: PathBuf,
    directory: PathBuf,
    source: &'static str,
}

async fn prepare_sdk(
    provider: NativeProvider,
    project: &Entity<Project>,
    cwd: &Path,
    cx: &mut AsyncApp,
) -> Result<Sdk> {
    static INSTALL: Mutex<()> = Mutex::new(());
    let (package, version, source) = match provider {
        NativeProvider::Claude => (
            "@anthropic-ai/claude-agent-sdk",
            "0.3.353",
            include_str!("claude.mjs"),
        ),
        NativeProvider::OpenCode => ("@opencode/client", "2.6.4", include_str!("opencode.mjs")),
        NativeProvider::Codex => anyhow::bail!("Codex does not use a Node SDK"),
    };
    let resources = project
        .read_with(cx, |project, _| project.managed_resources().cloned())
        .context("Node runtime unavailable")?;
    let bill = ResourceExecutionBill {
        root: ExecutionBillRoot::AgentServer {
            name: provider.label().into(),
        },
        reasoning: vec![format!("Run {package}@{version}").into()],
        source: Some(project.entity_id()),
    };
    let node = ManagedResourceStore::execute::<node_runtime::Npm, _>(
        &resources,
        "node".into(),
        node_runtime::NodeBinaryPath,
        bill.clone(),
        cx,
    )
    .await??;
    let directory = paths::external_agents_dir()
        .join("native")
        .join(provider.id().as_ref())
        .join(version);
    let _guard = INSTALL.lock().await;
    smol::fs::create_dir_all(&directory).await?;
    let directory = smol::fs::canonicalize(directory).await?;
    ensure!(
        !directory.starts_with(cwd),
        "SDK directory must be outside the project"
    );
    let modules = directory.join("node_modules");
    if node_runtime::read_package_installed_version(modules.clone(), package)
        .await?
        .is_none_or(|installed| installed.to_string() != version)
    {
        smol::fs::write(directory.join("package.json"), br#"{"private":true}"#).await?;
        let result = ManagedResourceStore::execute::<node_runtime::Npm, _>(
            &resources,
            "node".into(),
            node_runtime::RunNpmSubcommand {
                directory: Some(directory.clone()),
                subcommand: "install".into(),
                args: vec![
                    format!("{package}@{version}"),
                    "--ignore-scripts".into(),
                    "--save-exact".into(),
                    "--no-fund".into(),
                    "--no-audit".into(),
                ],
            },
            bill,
            cx,
        )
        .await??;
        ensure!(
            result.status.success(),
            "Failed to install {package}@{version}"
        );
    }
    ensure!(
        smol::fs::canonicalize(modules.join(package))
            .await?
            .starts_with(&directory)
            && node_runtime::read_package_installed_version(modules, package)
                .await?
                .is_some_and(|actual| actual.to_string() == version),
        "Missing or mismatched native SDK"
    );
    Ok(Sdk {
        node,
        directory,
        source,
    })
}

fn program(path: PathBuf, cwd: &Path) -> Result<PathBuf> {
    let target = path.canonicalize()?;
    ensure!(
        path.is_absolute()
            && !target.starts_with(cwd)
            && !path.starts_with(cwd)
            && target.is_file(),
        "Native runtime must be installed outside the project"
    );
    Ok(target)
}

fn codex_home(cwd: &Path, home: &Path) -> Result<PathBuf> {
    ensure!(home.is_absolute(), "CODEX_HOME must be absolute");
    let canonical = if home.exists() {
        home.canonicalize()?
    } else {
        ensure!(!home.is_symlink(), "Invalid Codex home symlink");
        home.parent()
            .context("Invalid Codex home")?
            .canonicalize()?
            .join(home.file_name().context("Invalid Codex home")?)
    };
    ensure!(
        !canonical.starts_with(cwd),
        "CODEX_HOME must be outside the project"
    );
    Ok(canonical)
}

fn prepare(
    provider: NativeProvider,
    cwd: PathBuf,
    sdk: Option<Sdk>,
    executor: gpui::BackgroundExecutor,
) -> Result<Launch> {
    ensure!(cwd.is_dir(), "Native project folder is unavailable");
    let path = env::join_paths(
        env::split_paths(&env::var_os("PATH").unwrap_or_default()).filter(|path| {
            path.is_absolute()
                && path
                    .canonicalize()
                    .is_ok_and(|entry| !entry.starts_with(&cwd))
        }),
    )?;
    let resolve = |name: &str| -> Result<PathBuf> {
        let binary = which::which_in(name, Some(&path), &cwd)
            .with_context(|| format!("Install {name} and make it available on PATH"))?;
        program(binary, &cwd)
    };
    let (mut command, module) = if let Some(sdk) = sdk {
        let mut file = tempfile::Builder::new()
            .suffix(".mjs")
            .tempfile_in(&sdk.directory)?;
        writeln!(file, "{}\n{}", sdk.source, include_str!("host.mjs"))?;
        let mut node = Command::new(program(sdk.node, &cwd)?);
        node.current_dir(sdk.directory).arg(file.path());
        (node, Some(file))
    } else {
        let mut codex = Command::new(resolve("codex")?);
        codex
            .current_dir(&cwd)
            .args(["app-server", "--listen", "stdio://"]);
        (codex, None)
    };
    command.env_clear().env("PATH", &path);
    for key in [
        "HOME",
        "USER",
        "LOGNAME",
        "LANG",
        "LC_ALL",
        "TMPDIR",
        "TEMP",
        "TMP",
        "SystemRoot",
        "COMSPEC",
        "PATHEXT",
        "USERPROFILE",
        "LOCALAPPDATA",
        "APPDATA",
        "XDG_DATA_HOME",
        "XDG_CONFIG_HOME",
        "XDG_CACHE_HOME",
        "XDG_STATE_HOME",
        "XDG_RUNTIME_DIR",
        "SHELL",
        "SSL_CERT_FILE",
        "SSL_CERT_DIR",
        "HTTPS_PROXY",
        "HTTP_PROXY",
        "NO_PROXY",
    ] {
        if let Some(value) = env::var_os(key) {
            command.env(key, value);
        }
    }
    let mut executable = None;
    match provider {
        NativeProvider::Codex => {
            let home = env::var_os("CODEX_HOME")
                .map(PathBuf::from)
                .unwrap_or_else(|| paths::home_dir().join(".codex"));
            command.env("CODEX_HOME", codex_home(&cwd, &home)?);
        }
        NativeProvider::Claude => {
            let directory = paths::external_agents_dir().join("native/claude-config");
            std::fs::create_dir_all(&directory)?;
            ensure!(
                !directory.canonicalize()?.starts_with(&cwd),
                "Claude configuration must be outside the project"
            );
            command.env("CLAUDE_CONFIG_DIR", directory).env(
                "ANTHROPIC_API_KEY",
                env::var_os("ANTHROPIC_API_KEY").context("Claude API key unavailable")?,
            );
        }
        NativeProvider::OpenCode => executable = Some(resolve("opencode")?),
    }
    Ok(Launch {
        executor,
        command,
        cwd,
        executable,
        module,
    })
}

pub(super) fn login(project: WeakEntity<Project>, cx: &mut App) -> gpui::Task<Result<()>> {
    let version = release_channel::AppVersion::global(cx).to_string();
    cx.spawn(async move |cx| {
        let project = project.upgrade().context("Project was closed")?;
        let trust =
            cx.update(|cx| Trust::new(&project, &project.read(cx).default_path_list(cx), cx))?;
        let cwd = trust.root.clone();
        let revoked = trust.revoked.clone();
        smol::future::or(
            async {
                let executor = cx.background_executor().clone();
                let (mut wire, id, url) = cx
                    .background_spawn(async move {
                        let launch =
                            prepare(NativeProvider::Codex, cwd.canonicalize()?, None, executor)?;
                        let mut wire = super::wire::Wire::spawn(launch)?;
                        super::codex::initialize(&mut wire, &version).await?;
                        let result = wire
                            .call("account/login/start", serde_json::json!({"type":"chatgpt"}))
                            .await?;
                        let (id, url) = super::codex::login_details(&result)?;
                        anyhow::Ok((wire, id, url))
                    })
                    .await?;
                cx.update(|cx| {
                    trust.check(cx)?;
                    cx.open_url(&url);
                    anyhow::Ok(())
                })?;
                let executor = cx.background_executor().clone();
                cx.background_spawn(async move {
                    smol::future::or(
                        async {
                            loop {
                                let frame = wire.next().await?;
                                if frame["method"] == "account/login/completed"
                                    && frame["params"]["loginId"] == id
                                {
                                    ensure!(
                                        frame["params"]["success"] == true,
                                        "Codex could not complete ChatGPT sign-in"
                                    );
                                    super::codex::account(&mut wire).await?;
                                    return Ok(());
                                }
                                if frame.get("id").is_some() {
                                    wire.reject(&frame["id"]).await?;
                                }
                            }
                        },
                        async {
                            executor.timer(Duration::from_secs(300)).await;
                            Err(anyhow!("Codex sign-in timed out"))
                        },
                    )
                    .await
                })
                .await
            },
            async move {
                revoked.recv().await.ok();
                Err(anyhow!("Project access was revoked"))
            },
        )
        .await
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn codex_home_cannot_resolve_inside_project() -> Result<()> {
        let root = tempfile::tempdir()?;
        let root = root.path().canonicalize()?;
        let project = root.join("project");
        std::fs::create_dir(&project)?;
        assert!(codex_home(&project, Path::new("relative")).is_err());
        assert!(codex_home(&project, &project.join("nested")).is_err());
        assert_eq!(codex_home(&project, &root)?, root);
        Ok(())
    }
}
