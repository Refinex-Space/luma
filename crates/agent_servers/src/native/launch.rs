use super::{
    NativeProvider, acp,
    auth::{self, Action},
    domain::SessionInfo,
    runtime::Driver,
};
use anyhow::{Context as _, Result, anyhow, ensure};
use futures::channel::oneshot;
use gpui::{App, AppContext as _, AsyncApp, Entity, EntityId, Subscription, WeakEntity};
use managed_resources::{ExecutionBillRoot, ManagedResourceStore, ResourceExecutionBill};
use project::{
    Project,
    trusted_worktrees::{TrustedWorktrees, TrustedWorktreesEvent},
};
use smol::lock::Mutex;
use std::{
    env,
    ffi::{OsStr, OsString},
    io::Write,
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};
use util::path_list::PathList;

pub(crate) struct Trust {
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

    pub(crate) fn project_root(&self, cx: &mut App) -> Result<Entity<project::Worktree>> {
        self.check(cx)?;
        let project = self.project.upgrade().context("Project was closed")?;
        project
            .read(cx)
            .visible_worktrees(cx)
            .find(|tree| tree.entity_id() == self.tree)
            .context("Project is no longer available")
    }

    pub fn check(&self, cx: &mut App) -> Result<()> {
        let project = self.project.upgrade().context("Project was closed")?;
        ensure!(
            !self.revoked.is_closed()
                && super::ide::allowed(&project, cx)
                && verify(&project, &self.root, cx)? == self.tree,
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

#[cfg(feature = "test-support")]
static OPENCODE_FIXTURE: std::sync::OnceLock<(PathBuf, Vec<String>)> = std::sync::OnceLock::new();

#[cfg(feature = "test-support")]
static CLAUDE_FIXTURE: std::sync::OnceLock<(PathBuf, Vec<String>)> = std::sync::OnceLock::new();

impl NativeProvider {
    #[cfg(feature = "test-support")]
    pub fn use_claude_fixture(program: PathBuf, args: Vec<String>) -> Result<()> {
        ensure!(
            program.is_absolute() && program.is_file(),
            "Missing fixture"
        );
        CLAUDE_FIXTURE
            .set((program, args))
            .map_err(|_| anyhow!("Fixture already installed"))
    }

    #[cfg(feature = "test-support")]
    pub fn use_opencode_fixture(program: PathBuf, args: Vec<String>) -> Result<()> {
        ensure!(
            program.is_absolute() && program.is_file(),
            "Missing fixture"
        );
        OPENCODE_FIXTURE
            .set((program, args))
            .map_err(|_| anyhow!("Fixture already installed"))
    }

    pub fn claude_user_config(cx: &App) -> bool {
        use gpui::ReadGlobal as _;
        settings::SettingsStore::global(cx)
            .raw_user_settings()
            .and_then(|user| user.content.agent.as_ref())
            .and_then(|agent| agent.claude_sdk_user_config)
            .unwrap_or(false)
    }
}

pub(super) fn claude_identity(key: &OsStr) -> [u8; 32] {
    use sha2::{Digest as _, Sha256};
    Sha256::new()
        .chain_update(b"luma-sdk-profile-v1")
        .chain_update(key.as_encoded_bytes())
        .finalize()
        .into()
}

fn claude_config(base: &Path, cwd: &Path, key: &OsStr) -> Result<PathBuf> {
    use std::fmt::Write as _;
    let mut profile = String::new();
    for byte in claude_identity(key) {
        write!(&mut profile, "{byte:02x}")?;
    }
    std::fs::create_dir_all(base)?;
    let base = base.canonicalize()?;
    ensure!(
        !base.starts_with(cwd),
        "Claude configuration must be outside the project"
    );
    // Never fall back to a shared history, even if the previous account used the same workspace.
    let mut current = base;
    for name in ["claude-config", profile.as_str()] {
        current.push(name);
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt as _;
            builder.mode(0o700);
        }
        if let Err(error) = builder.create(&current)
            && error.kind() != std::io::ErrorKind::AlreadyExists
        {
            return Err(error.into());
        }
        ensure!(
            current.symlink_metadata()?.is_dir() && current.canonicalize()? == current,
            "Untrusted Claude configuration directory"
        );
    }
    Ok(current)
}

pub(super) struct Launch {
    pub executor: gpui::BackgroundExecutor,
    pub command: Command,
    pub cwd: PathBuf,
    pub executable: Option<PathBuf>,
    pub module: Option<tempfile::NamedTempFile>,
}

impl Launch {
    /// Codex and Node return ordinary drive and UNC paths even when started
    /// with an extended-length path. Keep the same spelling for every RPC,
    /// including exact-match history filters and later settings notifications.
    pub(super) fn protocol_cwd(&self) -> PathBuf {
        if let Some(path) = self
            .cwd
            .to_str()
            .and_then(|path| path.strip_prefix(r"\\?\"))
        {
            if let Some(share) = path.strip_prefix(r"UNC\") {
                return PathBuf::from(format!(r"\\{share}"));
            }
            if matches!(path.as_bytes(), [drive, b':', b'\\', ..] if drive.is_ascii_alphabetic()) {
                return PathBuf::from(path);
            }
        }
        self.cwd.clone()
    }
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
        #[cfg(feature = "test-support")]
        if let Some((program,args)) = match provider {
            NativeProvider::Claude => CLAUDE_FIXTURE.get(),
            NativeProvider::OpenCode => OPENCODE_FIXTURE.get(),
            NativeProvider::Codex => None,
        } {
            cx.update(|cx| trust.check(cx))?;
            let executor = cx.background_executor().clone();
            let mut command = Command::new(program);
            command.env_clear().env("PATH", "/usr/bin:/bin").args(args).current_dir(&cwd);
            if provider==NativeProvider::Claude { command.env("LUMA_CLAUDE_FIXTURE","1"); }
            let launch = Launch { executor: executor.clone(), command, cwd, executable: None, module: None };
            return cx.background_spawn(async move {
                Driver::open(provider, launch, session, fork, version, false).await
            }).await;
        }
        let user_config = provider == NativeProvider::Claude && cx.update(|cx| NativeProvider::claude_user_config(cx));
        let sdk = match provider {
            NativeProvider::Codex => None,
            NativeProvider::Claude | NativeProvider::OpenCode => {
                if provider == NativeProvider::Claude {
                    ensure!(has_anthropic_key(), "Claude Agent SDK requires ANTHROPIC_API_KEY. Claude subscriptions are not used.");
                }
                Some(prepare_sdk(provider, project, &cwd, true, cx).await?)
            }
        };
        cx.update(|cx| trust.check(cx))?;
        let prompt_suggestions = provider == NativeProvider::Claude
            && cx.update(|cx| acp_thread::prompt_suggestions_enabled(&provider.id().0, cx))
            && !env::var("CLAUDE_CODE_ENABLE_PROMPT_SUGGESTION").is_ok_and(|value|
                matches!(value.trim().to_ascii_lowercase().as_str(), "false" | "0" | "no" | "off")
            );
        let revoked = trust.revoked.clone();
        let executor = cx.background_executor().clone();
        cx.background_spawn(async move {
            let mut launch = prepare(provider, cwd, sdk, executor.clone())?;
            if user_config {
                launch.command.env("LUMA_CLAUDE_SDK_CONFIG", "user");
            }
            ensure!(!revoked.is_closed(), "Project access was revoked");
            smol::future::or(Driver::open(provider, launch, session, fork, version, prompt_suggestions), async {
                executor.timer(Duration::from_secs(60)).await;
                Err(anyhow!("Timed out starting native runtime"))
            }).await
        }).await
    }, async move {
        revoked.recv().await.ok();
        Err(anyhow!("Project access was revoked"))
    }).await
}

pub(super) struct Sdk {
    node: PathBuf,
    directory: PathBuf,
    source: &'static str,
    open_code: Option<(PathBuf, &'static str)>,
}

struct SdkPackage {
    provider: NativeProvider,
    name: &'static str,
    version: &'static str,
    source: &'static str,
}

pub(super) const CLAUDE_SDK_VERSION: &str = CLAUDE_SDK.version;
const CLAUDE_SDK: SdkPackage = SdkPackage {
    provider: NativeProvider::Claude,
    name: "@anthropic-ai/claude-agent-sdk",
    version: "0.3.358",
    source: include_str!("claude.mjs"),
};
const OPENCODE_CLIENT: SdkPackage = SdkPackage {
    provider: NativeProvider::OpenCode,
    name: "@opencode/client",
    version: "2.6.7",
    source: include_str!("opencode.mjs"),
};

const OPEN_CODE_VERSIONS: [&str; 3] = ["2.4.4", "2.6.4", "2.6.7"];

#[derive(Debug, thiserror::Error)]
#[error(
    "Install a supported OpenCode 2 release (2.4.4, 2.6.4 or 2.6.7), or choose Terminal or ACP."
)]
pub(super) struct IncompatibleOpenCode;

fn open_code_version(output: &[u8]) -> Result<&'static str> {
    let version = std::str::from_utf8(output)?.trim();
    let version = version.strip_prefix("opencode v").unwrap_or(version);
    OPEN_CODE_VERSIONS
        .into_iter()
        .find(|known| *known == version)
        .context(IncompatibleOpenCode)
}

async fn open_code_client(
    cwd: &Path,
    executor: gpui::BackgroundExecutor,
) -> Result<(PathBuf, &'static str)> {
    let path = search_path(Some(cwd))?;
    let executable = resolve("opencode", &path, Some(cwd))?;
    // The probe runs outside the project without loading the session's login,
    // provider configuration or project plugins.
    let home = tempfile::tempdir()?;
    let mut probe = util::command::new_command(&executable);
    probe
        .arg("--version")
        .current_dir(home.path())
        .env_clear()
        .env("PATH", path)
        .env("HOME", home.path())
        .env("USERPROFILE", home.path())
        .env("OPENCODE_DISABLE_MODELS_FETCH", "1")
        .env("OPENCODE_DISABLE_AUTOUPDATE", "1")
        .env("OPENCODE_DISABLE_PROJECT_CONFIG", "1")
        .env("OPENCODE_DISABLE_CLAUDE_CODE", "1")
        .kill_on_drop(true);
    for name in ["SystemRoot", "TEMP", "TMP", "TMPDIR", "PATHEXT"] {
        if let Some(value) = env::var_os(name) {
            probe.env(name, value);
        }
    }
    let version = smol::future::or(
        async {
            let result = probe.output().await.context("Unable to start OpenCode 2")?;
            ensure!(
                result.status.success(),
                "OpenCode version check failed. Update the CLI or choose Terminal."
            );
            open_code_version(&result.stdout)
        },
        async {
            executor.timer(Duration::from_secs(8)).await;
            anyhow::bail!("OpenCode version check timed out")
        },
    )
    .await?;
    Ok((executable, version))
}

impl SdkPackage {
    fn directory(&self) -> PathBuf {
        paths::external_agents_dir()
            .join("native")
            .join(self.provider.id().as_ref())
            .join(self.version)
    }

    async fn installed_open_code() -> NativeSdkStatus {
        // A passive settings lookup must not execute a CLI. The actual probe
        // selects and verifies the matching version on connect.
        let mut result = NativeSdkStatus::OnDemand;
        for version in OPEN_CODE_VERSIONS {
            let package = SdkPackage {
                version,
                ..OPENCODE_CLIENT
            };
            match package.status(&package.directory()).await {
                NativeSdkStatus::Installed => return NativeSdkStatus::Installed,
                NativeSdkStatus::Unavailable => result = NativeSdkStatus::Unavailable,
                NativeSdkStatus::OnDemand => {}
            }
        }
        result
    }

    async fn status(&self, directory: &Path) -> NativeSdkStatus {
        let modules = directory.join("node_modules");
        let manifest = modules.join(self.name).join("package.json");
        let manifest = match manifest.canonicalize() {
            Ok(path) => path,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return NativeSdkStatus::OnDemand;
            }
            Err(_) => return NativeSdkStatus::Unavailable,
        };
        if !directory
            .canonicalize()
            .is_ok_and(|root| manifest.starts_with(root))
            || !manifest.is_file()
        {
            return NativeSdkStatus::Unavailable;
        }
        match node_runtime::read_package_installed_version(modules, self.name).await {
            Ok(Some(installed)) if installed.to_string() == self.version => {
                NativeSdkStatus::Installed
            }
            Ok(_) => NativeSdkStatus::OnDemand,
            Err(_) => NativeSdkStatus::Unavailable,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum NativeSdkStatus {
    Installed,
    OnDemand,
    Unavailable,
}

pub struct NativeRuntimeDependencies {
    terminal_programs: [Option<PathBuf>; 3],
    pub codex_cli: bool,
    pub codex_home_valid: bool,
    pub anthropic_key_set: bool,
    pub claude_sdk: NativeSdkStatus,
    pub opencode_cli: bool,
    pub opencode_client: NativeSdkStatus,
}

impl NativeRuntimeDependencies {
    pub fn terminal_program(&self, provider: NativeProvider) -> Option<&Path> {
        NativeProvider::ALL
            .into_iter()
            .zip(&self.terminal_programs)
            .find(|(candidate, _)| *candidate == provider)
            .and_then(|(_, program)| program.as_deref())
    }

    /// Do not acquire managed resources or ask a CLI for its version here.
    /// Either operation can start a process or prompt for permission.
    pub fn check(project: Option<&Project>, cx: &App) -> gpui::Task<Self> {
        let root = project
            .filter(|project| project.is_local())
            .and_then(|project| {
                let mut trees = project.visible_worktrees(cx);
                let tree = trees.next()?;
                let tree = tree.read(cx);
                (!tree.is_single_file() && trees.next().is_none()).then(|| tree.abs_path())
            });
        cx.background_spawn(async move {
            let cwd = root.and_then(|path| path.canonicalize().ok());
            let cwd = cwd.as_deref();
            let search = search_path(cwd).ok();
            let terminal_programs = NativeProvider::ALL
                .map(|provider| resolve(provider.cli(), search.as_ref()?, cwd).ok());
            let [codex, _, opencode] = &terminal_programs;
            let home = codex_home_path();
            Self {
                codex_cli: codex.is_some(),
                codex_home_valid: cwd
                    .map_or_else(|| home.is_absolute(), |cwd| codex_home(cwd, &home).is_ok()),
                anthropic_key_set: has_anthropic_key(),
                claude_sdk: CLAUDE_SDK.status(&CLAUDE_SDK.directory()).await,
                opencode_cli: opencode.is_some(),
                opencode_client: SdkPackage::installed_open_code().await,
                terminal_programs,
            }
        })
    }
}

fn has_anthropic_key() -> bool {
    env::var_os("ANTHROPIC_API_KEY").is_some_and(|value| !value.is_empty())
}

pub(super) async fn prepare_sdk(
    provider: NativeProvider,
    project: &Entity<Project>,
    cwd: &Path,
    install: bool,
    cx: &mut AsyncApp,
) -> Result<Sdk> {
    static INSTALL: Mutex<()> = Mutex::new(());
    let mut open_code = None;
    let sdk = match provider {
        NativeProvider::Claude => CLAUDE_SDK,
        NativeProvider::OpenCode => {
            let root = cwd.to_owned();
            let executor = cx.background_executor().clone();
            let (executable, version) = cx
                .background_spawn(async move { open_code_client(&root, executor).await })
                .await?;
            open_code = Some((executable, version));
            SdkPackage {
                version,
                ..OPENCODE_CLIENT
            }
        }
        NativeProvider::Codex => anyhow::bail!("Codex does not use a Node SDK"),
    };
    let (package, version, source) = (sdk.name, sdk.version, sdk.source);
    let directory = sdk.directory();
    if !install {
        ensure!(
            sdk.status(&directory).await == NativeSdkStatus::Installed,
            "Install {package}@{version} before testing the connection"
        );
    }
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
        ensure!(
            install,
            "SDK installation changed during the connection test"
        );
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
    if provider == NativeProvider::Claude {
        let installed = directory.clone();
        cx.background_spawn(async move { verify_claude_package(&installed) })
            .await?;
    }
    if provider == NativeProvider::OpenCode {
        for name in ["@opencode/client", "@opencode/protocol", "@opencode/schema"] {
            let modules = directory.join("node_modules");
            ensure!(
                modules.join(name).canonicalize()?.starts_with(&directory)
                    && node_runtime::read_package_installed_version(modules, name)
                        .await?
                        .is_some_and(|actual| actual.to_string() == version),
                "Missing or incompatible OpenCode client component"
            );
        }
    }
    Ok(Sdk {
        node,
        open_code,
        directory,
        source,
    })
}

pub(super) fn verify_claude_package(directory: &Path) -> Result<()> {
    use sha2::{Digest as _, Sha256};
    let os = match env::consts::OS {
        "macos" => "darwin",
        "windows" => "win32",
        "linux" => "linux",
        _ => anyhow::bail!("Unsupported Claude SDK platform"),
    };
    let arch = match env::consts::ARCH {
        "aarch64" => "arm64",
        "x86_64" => "x64",
        _ => anyhow::bail!("Unsupported Claude SDK architecture"),
    };
    let suffix = if cfg!(target_env = "musl") {
        "-musl"
    } else {
        ""
    };
    let platform = format!("{os}-{arch}{suffix}");
    let package = directory.join("node_modules").join(CLAUDE_SDK.name);
    let metadata = |file: PathBuf| -> Result<serde_json::Value> {
        ensure!(
            file.canonicalize()?.starts_with(directory),
            "Invalid Claude package location"
        );
        Ok(serde_json::from_slice(&std::fs::read(file)?)?)
    };
    let manifest = metadata(package.join("manifest.json"))?;
    let target = &manifest["platforms"][&platform];
    let module = directory
        .join("node_modules")
        .join(format!("{}-{platform}", CLAUDE_SDK.name));
    let binary = module.join(if cfg!(windows) {
        "claude.exe"
    } else {
        "claude"
    });
    ensure!(
        manifest["version"] == "2.1.358"
            && metadata(module.join("package.json"))?["version"] == CLAUDE_SDK.version
            && package
                .join("sdk.mjs")
                .canonicalize()?
                .starts_with(directory)
            && binary.canonicalize()?.starts_with(directory),
        "Missing or mismatched Claude Code executable"
    );
    let mut input = std::fs::File::open(binary)?;
    ensure!(
        target["size"] == input.metadata()?.len(),
        "Truncated Claude Code executable"
    );
    let mut actual = Sha256::new();
    std::io::copy(&mut input, &mut actual)?;
    ensure!(
        target["checksum"] == format!("{:x}", actual.finalize()),
        "Invalid Claude Code executable"
    );
    Ok(())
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

fn codex_home_path() -> PathBuf {
    env::var_os("CODEX_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| paths::home_dir().join(".codex"))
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

fn search_path(cwd: Option<&Path>) -> Result<OsString> {
    let path = env::var_os("PATH").unwrap_or_default();
    let paths = env::split_paths(&path);
    // Finder may launch before the login environment has been imported. Never
    // source a shell or project activation script to look up an agent.
    #[cfg(target_os = "macos")]
    let paths = paths.chain([
        paths::home_dir().join(".local/bin"),
        paths::home_dir().join(".opencode/bin"),
        PathBuf::from("/opt/homebrew/bin"),
        PathBuf::from("/usr/local/bin"),
    ]);
    Ok(env::join_paths(
        paths.filter(|path| allowed_search_directory(path, cwd)),
    )?)
}

fn allowed_search_directory(path: &Path, cwd: Option<&Path>) -> bool {
    path.is_absolute()
        && path
            .canonicalize()
            .is_ok_and(|entry| !cwd.is_some_and(|cwd| entry.starts_with(cwd)))
}

fn resolve(name: &str, path: &OsStr, cwd: Option<&Path>) -> Result<PathBuf> {
    if cfg!(windows) {
        return resolve_windows(
            name,
            path,
            cwd,
            env::var_os("LOCALAPPDATA").as_deref().map(Path::new),
            env::var_os("APPDATA").as_deref().map(Path::new),
        );
    }
    let binary = which::which_in(name, Some(path), cwd.unwrap_or_else(|| paths::home_dir()))
        .with_context(|| format!("Install {name} and make it available on PATH"))?;
    resolve_installed_program(name, binary, cwd, false)
}

fn resolve_windows(
    name: &str,
    path: &OsStr,
    cwd: Option<&Path>,
    local: Option<&Path>,
    roaming: Option<&Path>,
) -> Result<PathBuf> {
    // A running desktop may not have inherited an installer's PATH update.
    // Search the user install locations last, without changing the child's PATH.
    let standalone = local
        .filter(|_| name == "codex")
        .map(|root| root.join("Programs/OpenAI/Codex/bin"));
    let npm = roaming.map(|root| root.join("npm"));
    let defaults = standalone
        .into_iter()
        .chain(npm)
        .filter(|path| allowed_search_directory(path, cwd));
    let mut failure = None;
    for directory in env::split_paths(path).chain(defaults) {
        if !directory.is_absolute() {
            continue;
        }
        for extension in ["exe", "cmd", "ps1"] {
            let candidate = directory.join(format!("{name}.{extension}"));
            if !candidate.is_file() {
                continue;
            }
            match resolve_installed_program(name, candidate, cwd, true) {
                Ok(program) => return Ok(program),
                Err(error) => {
                    failure.get_or_insert(error);
                }
            }
        }
    }
    Err(failure.unwrap_or_else(|| anyhow!("Install {name} and make it available on PATH")))
}

fn resolve_installed_program(
    name: &str,
    binary: PathBuf,
    cwd: Option<&Path>,
    windows: bool,
) -> Result<PathBuf> {
    let binary = match cwd {
        Some(cwd) => program(binary, cwd)?,
        None if windows => binary.canonicalize()?,
        None => binary,
    };
    if validate_terminal_program(&binary, windows).is_ok() {
        return Ok(binary);
    }
    let native = windows_npm_executable(name, &binary, cwd).context(ui::t(
        "This Windows launcher is not supported. Install the agent's native .exe on PATH.",
    ))?;
    validate_terminal_program(&native, true)?;
    Ok(native)
}

fn windows_npm_executable(name: &str, shim: &Path, cwd: Option<&Path>) -> Option<PathBuf> {
    // Never interpret a command script or take a path from it. Only the
    // fixed native entries from the CLI packages may go directly to ConPTY.
    if !shim.file_stem()?.eq_ignore_ascii_case(name)
        || !["cmd", "ps1"].iter().any(|extension| {
            shim.extension()
                .is_some_and(|value| value.eq_ignore_ascii_case(extension))
        })
    {
        return None;
    }
    let directory = shim.parent()?;
    let modules = if directory.ends_with(".bin") && directory.parent()?.ends_with("node_modules") {
        directory.parent()?.to_owned()
    } else {
        directory.join("node_modules")
    };
    let (package, entry) = match name {
        "codex" => ("@openai/codex", "bin/codex.js"),
        "claude" => ("@anthropic-ai/claude-code", "bin/claude.exe"),
        "opencode" => {
            let package = match (
                modules.join("@opencode/cli").try_exists().ok()?,
                modules.join("opencode-ai").try_exists().ok()?,
            ) {
                (true, false) => "@opencode/cli",
                (false, true) => "opencode-ai",
                // Both package generations own the same shim name.
                _ => return None,
            };
            (package, "bin/opencode.exe")
        }
        _ => return None,
    };
    let installed = |path: &Path| {
        path.canonicalize().is_ok_and(|resolved| {
            resolved == path
                && resolved.is_file()
                && !cwd.is_some_and(|root| resolved.starts_with(root))
        })
    };
    let manifest = |directory: &Path| -> Option<serde_json::Value> {
        let path = directory.join("package.json");
        if !installed(&path) || path.metadata().ok()?.len() > 1024 * 1024 {
            return None;
        }
        serde_json::from_slice(&std::fs::read(path).ok()?).ok()
    };
    let folder = modules.join(package);
    let cli = manifest(&folder)?;
    if cli["name"] != package || cli["bin"][name] != entry {
        return None;
    }
    let native = if name == "codex" {
        let (arch, triple) = match env::consts::ARCH {
            "x86_64" => ("x64", "x86_64-pc-windows-msvc"),
            "aarch64" => ("arm64", "aarch64-pc-windows-msvc"),
            _ => return None,
        };
        let dependency = format!("@openai/codex-win32-{arch}");
        let version = format!("{}-win32-{arch}", cli["version"].as_str()?);
        if cli["optionalDependencies"][&dependency] != format!("npm:@openai/codex@{version}") {
            return None;
        }
        let nested = folder.join("node_modules").join(&dependency);
        let platform = if nested.exists() {
            nested
        } else {
            modules.join(dependency)
        };
        let target = manifest(&platform)?;
        if target["name"] != package || target["version"] != version {
            return None;
        }
        let vendor = platform.join("vendor").join(triple);
        let binary = vendor.join("bin").join("codex.exe");
        // Older platform packages used codex/ instead. A broken or invalid
        // current entry must still fail the checks below.
        match binary.symlink_metadata() {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                vendor.join("codex").join("codex.exe")
            }
            _ => binary,
        }
    } else {
        folder.join(entry)
    };
    if !installed(&native) {
        return None;
    }
    let mut signature = [0; 2];
    std::io::Read::read_exact(&mut std::fs::File::open(&native).ok()?, &mut signature).ok()?;
    (signature == *b"MZ").then_some(native)
}

fn validate_terminal_program(program: &Path, windows: bool) -> Result<()> {
    // Passing a batch file to CreateProcess can invoke cmd.exe and reinterpret
    // shell metacharacters. Only directly executable programs reach ConPTY.
    ensure!(
        !windows
            || program
                .extension()
                .is_some_and(|extension| extension.eq_ignore_ascii_case("exe")),
        "A Windows shell wrapper cannot start directly. Install the agent's .exe on PATH."
    );
    Ok(())
}

impl NativeProvider {
    pub fn brand(self) -> &'static str {
        match self {
            Self::Codex => "Codex",
            Self::Claude => "Claude Code",
            Self::OpenCode => "OpenCode",
        }
    }

    fn cli(self) -> &'static str {
        match self {
            Self::Codex => "codex",
            Self::Claude => "claude",
            Self::OpenCode => "opencode",
        }
    }

    pub fn terminal_command(self, cwd: &Path) -> Result<Command> {
        let cwd = cwd.canonicalize()?;
        ensure!(cwd.is_dir(), "Agent terminal requires a project folder");
        let path = search_path(Some(&cwd))?;
        self.terminal_command_on_path(&cwd, &path)
    }

    fn terminal_command_on_path(self, cwd: &Path, path: &OsStr) -> Result<Command> {
        let program = resolve(self.cli(), path, Some(cwd))?;
        let mut command = Command::new(program);
        command.current_dir(cwd).env("PATH", path);
        if self == Self::Codex {
            command.env("CODEX_HOME", codex_home(cwd, &codex_home_path())?);
        } else if self == Self::Claude {
            // The PTY inherits its parent's environment and has only an
            // override map. env_remove here would silently restore Chat billing.
            command.env("ANTHROPIC_API_KEY", "");
        }
        Ok(command)
    }
}

pub(super) fn prepare(
    provider: NativeProvider,
    cwd: PathBuf,
    sdk: Option<Sdk>,
    executor: gpui::BackgroundExecutor,
) -> Result<Launch> {
    ensure!(cwd.is_dir(), "Native project folder is unavailable");
    let path = search_path(Some(&cwd))?;
    let mut open_code = None;
    let (mut command, module) = if let Some(sdk) = sdk {
        open_code = sdk.open_code;
        let mut file = tempfile::Builder::new()
            .suffix(".mjs")
            .tempfile_in(&sdk.directory)?;
        if provider == NativeProvider::OpenCode {
            writeln!(file, "{}", include_str!("opencode_ide.mjs"))?;
        }
        writeln!(file, "{}\n{}", sdk.source, include_str!("host.mjs"))?;
        let mut node = Command::new(program(sdk.node, &cwd)?);
        node.current_dir(sdk.directory).arg(file.path());
        (node, Some(file))
    } else {
        let mut codex = Command::new(resolve("codex", &path, Some(&cwd))?);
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
            command.env("CODEX_HOME", codex_home(&cwd, &codex_home_path())?);
        }
        NativeProvider::Claude => {
            let key = env::var_os("ANTHROPIC_API_KEY").context("Claude API key unavailable")?;
            let directory =
                claude_config(&paths::external_agents_dir().join("native"), &cwd, &key)?;
            command
                .env("CLAUDE_CONFIG_DIR", directory)
                .env("ANTHROPIC_API_KEY", key);
        }
        NativeProvider::OpenCode => {
            let (binary, version) = open_code.context("OpenCode client was not selected")?;
            executable = Some(program(binary, &cwd)?);
            command.env("LUMA_OPENCODE_CLIENT_VERSION", version);
        }
    }
    let launch = Launch {
        executor,
        command,
        cwd,
        executable,
        module,
    };
    // A name ending in a dot or space can denote a different directory
    // outside the verbatim namespace. Verify only our own trusted root.
    #[cfg(windows)]
    ensure!(
        launch.protocol_cwd().canonicalize()? == launch.cwd,
        "Native runtime cannot represent this project directory"
    );
    Ok(launch)
}

pub(super) fn login(
    project: WeakEntity<Project>,
    method: acp::AuthMethodId,
    cx: &mut App,
) -> gpui::Task<Result<()>> {
    match Action::login(method) {
        Ok(action) => authenticate(project, action, cx),
        Err(error) => gpui::Task::ready(Err(error)),
    }
}

pub(super) fn logout(project: WeakEntity<Project>, cx: &mut App) -> gpui::Task<Result<()>> {
    authenticate(project, Action::Logout, cx)
}

pub(super) fn authenticate(
    project: WeakEntity<Project>,
    action: Action,
    cx: &mut App,
) -> gpui::Task<Result<()>> {
    let version = release_channel::AppVersion::global(cx).to_string();
    let epoch = auth::identity_epoch();
    cx.spawn(async move |cx| {
        let project = project.upgrade().context("Project was closed")?;
        let trust =
            cx.update(|cx| Trust::new(&project, &project.read(cx).default_path_list(cx), cx))?;
        drop(project);
        let cwd = trust.root.clone();
        let revoked = trust.revoked.clone();
        let executor = cx.background_executor().clone();
        let mut wire = cx
            .background_spawn(async move {
                let launch = prepare(NativeProvider::Codex, cwd.canonicalize()?, None, executor)?;
                ensure!(!revoked.is_closed(), "Project access was revoked");
                let mut wire = super::wire::Wire::spawn(launch)?;
                super::codex::initialize_login(&mut wire, &version).await?;
                anyhow::Ok(wire)
            })
            .await?;
        cx.update(|cx| trust.check(cx))?;
        let (device_code, logout) = match action {
            Action::ApiKey => {
                cx.background_spawn(async move { auth::reuse_api_key(&mut wire).await })
                    .await?;
                cx.update(|cx| {
                    trust.check(cx)?;
                    super::status::NativeRuntimeActivity::signed_in(cx);
                    anyhow::Ok(())
                })?;
                return Ok(());
            }
            Action::Logout => (None, true),
            Action::Browser => (None, false),
            Action::Device(code) => (Some(code), false),
        };

        let change = auth::AccountChange::begin(epoch)?;
        let (present, challenge) = oneshot::channel();
        let (mut finish, result) = oneshot::channel();
        let revoked = trust.revoked.clone();
        let device = device_code.is_some();
        // Keep the wire alive after the view drops its Task. login/start can
        // still be in flight, so only this owner knows which loginId to cancel.
        cx.background_spawn(async move {
            let outcome = if finish.is_canceled() || revoked.is_closed() {
                Err(anyhow!("Codex account operation canceled"))
            } else if logout {
                auth::logout(&mut wire).await
            } else {
                let canceled = smol::future::or(finish.cancellation(), async {
                    revoked.recv().await.ok();
                });
                auth::sign_in(
                    &mut wire,
                    device,
                    present,
                    canceled,
                    Duration::from_secs(300),
                )
                .await
            };
            drop(change);
            if finish.send(outcome).is_err() {
                log::debug!("Codex account operation ended after its view closed");
            }
        })
        .detach();

        if !logout && let Ok(challenge) = challenge.await {
            cx.update(|cx| {
                trust.check(cx)?;
                if let Some(code) = device_code {
                    code.send(challenge.code.context("Missing Codex device code")?)
                        .map_err(|_| anyhow!("Sign-in view closed"))?;
                }
                cx.open_url(&challenge.url);
                anyhow::Ok(())
            })?;
        }
        result.await??;
        cx.update(|cx| {
            trust.check(cx)?;
            if logout {
                super::status::NativeRuntimeActivity::failed(
                    NativeProvider::Codex,
                    &acp_thread::AuthRequired::new().into(),
                    cx,
                );
            } else {
                super::status::NativeRuntimeActivity::signed_in(cx);
            }
            Ok(())
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_npm_shims_resolve_only_the_named_native_package() -> Result<()> {
        let temporary = tempfile::tempdir()?;
        let root = temporary.path().canonicalize()?;
        let cwd = root.join("project 工作树");
        std::fs::create_dir(&cwd)?;
        for (name, package) in [
            ("claude", "@anthropic-ai/claude-code"),
            ("opencode", "opencode-ai"),
            ("opencode", "@opencode/cli"),
        ] {
            let tools = root.join("Tools & CLI (稳定)").join(package);
            std::fs::create_dir_all(&tools)?;
            let shim = tools.join(format!("{name}.cmd"));
            std::fs::write(&shim, b"@echo off")?;
            let resolve = || resolve_installed_program(name, shim.clone(), Some(&cwd), true);
            assert!(resolve().is_err());
            let folder = tools.join("node_modules").join(package);
            std::fs::create_dir_all(folder.join("bin"))?;
            let manifest = folder.join("package.json");
            let entry = format!("bin/{name}.exe");
            let binary = folder.join(&entry);
            std::fs::write(&binary, b"MZ fixture")?;
            for invalid in [
                serde_json::json!({"name":"wrong","bin":{(name):entry}}),
                serde_json::json!({"name":package,"bin":{(name):"../other.exe"}}),
            ] {
                std::fs::write(&manifest, invalid.to_string())?;
                assert!(resolve().is_err());
            }
            std::fs::write(
                &manifest,
                serde_json::json!({"name":package,"bin":{(name):entry}}).to_string(),
            )?;
            assert_eq!(resolve()?, binary.canonicalize()?);
            if package == "@opencode/cli" {
                std::fs::create_dir_all(tools.join("node_modules/opencode-ai"))?;
                assert!(resolve().is_err());
            }
            #[cfg(unix)]
            {
                let unsafe_binary = cwd.join(format!("{name}-{}.exe", package.len()));
                std::fs::rename(&binary, &unsafe_binary)?;
                std::os::unix::fs::symlink(unsafe_binary, &binary)?;
                assert!(resolve().is_err());
            }
        }
        Ok(())
    }

    #[test]
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    fn windows_codex_resolves_a_matching_native_dependency_without_running_node() -> Result<()> {
        let temporary = tempfile::tempdir()?;
        let root = temporary.path().canonicalize()?;
        let cwd = root.join("project");
        let roaming = root.join("npm 工具 & scripts");
        let tools = roaming.join("npm");
        let modules = tools.join("node_modules");
        let package = modules.join("@openai/codex");
        std::fs::create_dir(&cwd)?;
        std::fs::create_dir_all(&package)?;
        let shim = tools.join("codex.ps1");
        std::fs::write(&shim, b"exit 1")?;
        let (arch, triple) = if cfg!(target_arch = "aarch64") {
            ("arm64", "aarch64-pc-windows-msvc")
        } else {
            ("x64", "x86_64-pc-windows-msvc")
        };
        let dependency = format!("@openai/codex-win32-{arch}");
        let platform = modules.join(&dependency);
        let binary = platform.join("vendor").join(triple).join("bin/codex.exe");
        std::fs::create_dir_all(binary.parent().context("package folder")?)?;
        std::fs::write(&binary, b"MZ fixture")?;
        let resolve = || resolve_windows("codex", OsStr::new(""), Some(&cwd), None, Some(&roaming));
        let manifest = platform.join("package.json");
        let install = |release: &str| -> Result<()> {
            let version = format!("{release}-win32-{arch}");
            std::fs::write(
                package.join("package.json"),
                serde_json::json!({
                    "name":"@openai/codex","version":release,"bin":{"codex":"bin/codex.js"},
                    "optionalDependencies":{(&dependency):format!("npm:@openai/codex@{version}")}
                })
                .to_string(),
            )?;
            assert!(resolve().is_err());
            std::fs::write(
                &manifest,
                serde_json::json!({"name":"@openai/codex","version":version}).to_string(),
            )?;
            Ok(())
        };
        std::fs::write(&manifest, br#"{"name":"@openai/codex","version":"old"}"#)?;
        install("0.179.0")?;
        assert_eq!(resolve()?, binary.canonicalize()?);
        std::fs::write(&binary, b"@echo off")?;
        assert!(resolve().is_err());

        let legacy = platform.join("vendor").join(triple).join("codex/codex.exe");
        std::fs::create_dir_all(legacy.parent().context("legacy package folder")?)?;
        std::fs::write(&legacy, b"MZ fixture")?;
        assert!(resolve().is_err());
        std::fs::remove_file(&binary)?;
        install("0.120.0")?;
        assert_eq!(resolve()?, legacy.canonicalize()?);
        Ok(())
    }

    #[test]
    fn windows_codex_discovery_preserves_path_priority_and_ignores_unsafe_candidates() -> Result<()>
    {
        let temporary = tempfile::tempdir()?;
        let root = temporary.path().canonicalize()?;
        let project = root.join("project");
        let tools = root.join("Tools & CLI");
        let local = root.join("Local Data");
        let standalone = local.join("Programs/OpenAI/Codex/bin");
        for directory in [&project, &tools, &standalone] {
            std::fs::create_dir_all(directory)?;
        }
        let path = env::join_paths([&project, &tools])?;
        let resolve = || resolve_windows("codex", &path, Some(&project), Some(&local), None);
        std::fs::write(project.join("codex.exe"), b"MZ project")?;
        std::fs::write(tools.join("codex.cmd"), b"@echo off")?;
        assert!(resolve().is_err());
        let installed = standalone.join("codex.exe");
        std::fs::write(&installed, b"MZ installed")?;
        assert_eq!(resolve()?, installed.canonicalize()?);
        let preferred = tools.join("codex.exe");
        std::fs::write(&preferred, b"MZ preferred")?;
        assert_eq!(resolve()?, preferred.canonicalize()?);
        Ok(())
    }

    #[test]
    #[cfg(unix)]
    fn windows_install_directory_cannot_delegate_executable_selection_to_the_project() -> Result<()>
    {
        use std::os::unix::fs::symlink;
        let temporary = tempfile::tempdir()?;
        let roaming = temporary.path().canonicalize()?;
        let project = roaming.join("project");
        std::fs::create_dir(&project)?;
        let outside = roaming.join("outside.exe");
        std::fs::write(&outside, b"MZ fixture")?;
        symlink(&project, roaming.join("npm"))?;
        symlink(outside, project.join("codex.exe"))?;
        assert!(
            resolve_windows(
                "codex",
                OsStr::new(""),
                Some(&project),
                None,
                Some(&roaming)
            )
            .is_err()
        );
        Ok(())
    }

    #[test]
    fn windows_agent_terminal_requires_a_direct_executable() {
        assert!(validate_terminal_program(Path::new("Tools & CLI/codex.EXE"), true).is_ok());
        for wrapper in ["codex.cmd", "claude.bat", "opencode.ps1", "agent.exe.cmd"] {
            assert!(validate_terminal_program(Path::new(wrapper), true).is_err());
        }
    }

    #[cfg(unix)]
    #[test]
    fn agent_terminal_resolves_only_the_selected_cli_and_separates_working_directory() -> Result<()>
    {
        use std::os::unix::fs::PermissionsExt as _;
        let root = tempfile::tempdir()?;
        let root = root.path().canonicalize()?;
        let cwd = root.join("project & 工作树");
        let tools = root.join("CLI with spaces");
        std::fs::create_dir(&cwd)?;
        std::fs::create_dir(&tools)?;
        for provider in NativeProvider::ALL {
            let program = tools.join(provider.cli());
            std::fs::write(&program, b"does not run during resolution")?;
            std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755))?;
            let command = provider.terminal_command_on_path(&cwd, tools.as_os_str())?;
            assert_eq!(command.get_program(), program.as_os_str());
            assert_eq!(command.get_current_dir(), Some(cwd.as_path()));
            assert_eq!(command.get_args().len(), 0);
            let key = command
                .get_envs()
                .find(|(key, _)| *key == "ANTHROPIC_API_KEY");
            assert_eq!(key.is_some(), provider == NativeProvider::Claude);
            if let Some((_, value)) = key {
                assert_eq!(value, Some(OsStr::new("")));
            }
        }
        Ok(())
    }

    #[test]
    fn claude_history_does_not_follow_another_identity_or_a_symlink() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let project = temp.path().join("project");
        let base = temp.path().join("native");
        let first = claude_config(&base, &project, OsStr::new("fixture-a"))?;
        let second = claude_config(&base, &project, OsStr::new("fixture-b"))?;
        assert_ne!(first, second);
        std::fs::write(first.join("history"), "session")?;
        assert!(!second.join("history").exists());
        assert_eq!(
            first,
            claude_config(&base, &project, OsStr::new("fixture-a"))?
        );
        #[cfg(unix)]
        {
            let alias = temp.path().join("alias");
            std::fs::create_dir(&alias)?;
            std::os::unix::fs::symlink(&first, alias.join("claude-config"))?;
            assert!(claude_config(&alias, &project, OsStr::new("fixture-b")).is_err());
        }
        Ok(())
    }

    #[test]
    fn open_code_selects_only_matched_client_contracts() -> Result<()> {
        for version in OPEN_CODE_VERSIONS {
            assert_eq!(
                open_code_version(format!("opencode v{version}\n").as_bytes())?,
                version
            );
        }
        for text in [
            "1.19.6",
            "opencode v2.4.4-dev",
            "opencode v2.6.7\nother",
            "2.17.9",
            "",
        ] {
            let error =
                open_code_version(text.as_bytes()).expect_err("only known versions may connect");
            assert!(error.is::<IncompatibleOpenCode>());
        }
        Ok(())
    }

    #[test]
    fn native_runtime_sdk_check_only_reports_the_pinned_installation() -> Result<()> {
        let root = tempfile::tempdir()?;
        let directory = root.path().join("sdk");
        for sdk in [CLAUDE_SDK, OPENCODE_CLIENT] {
            let package = directory.join("node_modules").join(sdk.name);
            let status = || smol::block_on(sdk.status(&directory));
            assert_eq!(status(), NativeSdkStatus::OnDemand);
            assert!(!package.exists());
            std::fs::create_dir_all(&package)?;
            let manifest = package.join("package.json");
            std::fs::write(&manifest, b"invalid")?;
            assert_eq!(status(), NativeSdkStatus::Unavailable);
            std::fs::write(&manifest, br#"{"version":"0.0.0"}"#)?;
            assert_eq!(status(), NativeSdkStatus::OnDemand);
            std::fs::write(
                &manifest,
                serde_json::json!({"version": sdk.version}).to_string(),
            )?;
            assert_eq!(status(), NativeSdkStatus::Installed);
        }
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn native_runtime_check_excludes_executables_inside_the_project() -> Result<()> {
        use std::os::unix::fs::PermissionsExt as _;
        let root = tempfile::tempdir()?;
        let root = root.path().canonicalize()?;
        let project = root.join("project");
        std::fs::create_dir(&project)?;
        let executable = project.join("codex");
        std::fs::write(&executable, b"does not run")?;
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o755))?;
        std::os::unix::fs::symlink(executable, root.join("codex"))?;
        assert!(resolve("codex", root.as_os_str(), None).is_ok());
        assert!(resolve("codex", root.as_os_str(), Some(&project)).is_err());
        Ok(())
    }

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
