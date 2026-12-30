mod application;
pub use application::PreparedJavaApplication;

use super::tests_run::TestFork;
use super::*;
use crate::debugger::session::{Session, SessionEndReason};
use crate::java_context::TestRelation;
use dap::{adapters::DebugAdapterBinary, client::JavaConnection};
use futures::channel::oneshot;
use futures::{AsyncRead, AsyncReadExt as _, FutureExt as _, channel::mpsc::UnboundedSender};
use gpui::TaskExt as _;
use std::{collections::BTreeMap, process::Stdio};
use util::process::Child;

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
struct Configuration {
    request: String,
    main_class: Option<String>,
    project_name: Option<String>,
    module_directory: Option<PathBuf>,
    jdk_version: Option<u32>,
    host_name: Option<String>,
    port: Option<u16>,
    stop_on_entry: bool,
    cwd: Option<PathBuf>,
    args: Vec<String>,
    vm_args: Vec<String>,
    env: BTreeMap<String, String>,
    test: Option<TestSpec>,
}

impl Configuration {
    fn parse(value: Value) -> Result<Self> {
        let config: Self =
            serde_json::from_value(value).context("Invalid Java debug configuration")?;
        let attach = config.request == "attach";
        ensure!(
            matches!(config.request.as_str(), "launch" | "attach"),
            "Choose Java launch or attach"
        );
        if attach {
            ensure!(
                config.host_name.as_deref().unwrap_or("127.0.0.1") == "127.0.0.1"
                    && config.port.is_some_and(|port| port > 0)
                    && config.main_class.is_none()
                    && config.test.is_none(),
                "Select an explicit local JDWP port"
            );
        } else {
            ensure!(
                config.port.is_none()
                    && config.host_name.is_none()
                    && config.test.is_some() != config.main_class.is_some(),
                "Choose one Java main class or test selection"
            );
        }
        if attach || config.test.is_some() {
            ensure!(
                config
                    .project_name
                    .as_deref()
                    .is_some_and(|value| !value.trim().is_empty())
                    && config.args.is_empty()
                    && config.vm_args.is_empty()
                    && config.env.is_empty()
                    && config.cwd.is_none()
                    && config.module_directory.is_none()
                    && config.jdk_version.is_none()
                    && !config.stop_on_entry,
                "Attach and Maven test configurations need a project without application arguments"
            );
        }
        if let Some(directory) = &config.module_directory {
            ensure!(
                !directory.as_os_str().is_empty()
                    && directory.components().all(|part| matches!(
                        part,
                        std::path::Component::Normal(_) | std::path::Component::CurDir
                    )),
                "Choose a module inside the Java project"
            );
        }
        ensure!(
            config.jdk_version.is_none_or(|version| version >= 8),
            "Choose JDK 8 or newer"
        );
        if let Some(name) = &config.main_class {
            ensure!(catalog::class_name(name), "Invalid Java main class");
        }
        ensure!(
            config
                .args
                .iter()
                .chain(config.vm_args.iter())
                .all(|arg| !arg.contains(['\0', '\r', '\n'])),
            "Invalid Java arguments"
        );
        for arg in &config.vm_args {
            ensure!(
                (arg.starts_with("-D")
                    || arg.starts_with("-Xmx")
                    || arg.starts_with("-Xms")
                    || arg.starts_with("-Xss")
                    || arg
                        .strip_prefix("-XX:ActiveProcessorCount=")
                        .is_some_and(|value| value.parse::<u16>().is_ok_and(|number| number > 0))
                    || matches!(arg.as_str(), "-ea" | "-da" | "--enable-preview"))
                    && !arg.starts_with("-Djava.class.path="),
                "Use JVM properties or memory options, without agents or classpath overrides"
            );
        }
        for (key, value) in &config.env {
            ensure!(
                !key.is_empty()
                    && !key.contains(['\0', '='])
                    && !value.contains('\0')
                    && !matches!(
                        key.to_ascii_uppercase().as_str(),
                        "JAVA_HOME"
                            | "JAVA_TOOL_OPTIONS"
                            | "JDK_JAVA_OPTIONS"
                            | "_JAVA_OPTIONS"
                            | "CLASSPATH"
                            | "LD_PRELOAD"
                            | "DYLD_INSERT_LIBRARIES"
                    ),
                "Invalid Java environment override"
            );
        }
        Ok(config)
    }
}

pub fn is_application(scenario: &DebugScenario) -> bool {
    scenario.adapter.as_ref() == dap::JAVA_JDT
        && scenario.config["request"] == "launch"
        && scenario.config["mainClass"].is_string()
        && scenario.config["test"].is_null()
        && scenario.tcp_connection.is_none()
        && scenario.build.is_none()
}

pub fn validate_scenario(scenario: &DebugScenario) -> Result<Option<u16>> {
    ensure!(
        scenario.build.is_none() && scenario.tcp_connection.is_none(),
        "Java uses the imported JDT project. Remove build and tcp_connection overrides"
    );
    let config = Configuration::parse(scenario.config.clone())?;
    Ok(config.port)
}

struct Program {
    executable: PathBuf,
    cwd: PathBuf,
    main: String,
    module: String,
    module_name: Option<String>,
    paths: Classpath,
    args: Vec<String>,
    vm_args: Vec<String>,
    env: BTreeMap<String, String>,
}

impl Program {
    fn listener<'a>(&self, request: &'a Value) -> Result<&'a str> {
        // Only the ephemeral debugger listener is supplied by the reverse request.
        // Reconstruct every other argument from the validated launch plan.
        let args = request["args"]
            .as_array()
            .context("Java adapter did not supply a command")?;
        let executable = args.first().and_then(Value::as_str).map(Path::new);
        ensure!(
            request["kind"] == "integrated"
                && request["cwd"].as_str().map(Path::new) == Some(&self.cwd)
                && executable == Some(&self.executable)
                && request["argsCanBeInterpretedByShell"] != true,
            "Unexpected Java launch or shell request"
        );
        let agent = args
            .get(1)
            .and_then(Value::as_str)
            .context("Missing JDWP listener")?;
        let address = agent
            .strip_prefix("-agentlib:jdwp=transport=dt_socket,server=n,suspend=y,address=")
            .context("Unexpected JVM transport")?;
        let (host, port) = address
            .rsplit_once(':')
            .context("Missing JDWP listener port")?;
        ensure!(
            matches!(host, "127.0.0.1" | "localhost")
                && port.bytes().all(|ch| ch.is_ascii_digit())
                && port.parse::<u16>()? > 0,
            "The debugger must listen on loopback"
        );
        Ok(agent)
    }

    fn entry_point(&self) -> String {
        self.module_name
            .as_ref()
            .map_or_else(|| self.main.clone(), |name| format!("{name}/{}", self.main))
    }

    fn command(&self, request: &Value) -> Result<std::process::Command> {
        self.jvm_command(Some(self.listener(request)?))
    }

    fn jvm_command(&self, agent: Option<&str>) -> Result<std::process::Command> {
        let mut command = util::command::new_std_command(&self.executable);
        command.current_dir(&self.cwd).envs(&self.env);
        for key in [
            "JAVA_TOOL_OPTIONS",
            "JDK_JAVA_OPTIONS",
            "_JAVA_OPTIONS",
            "CLASSPATH",
        ] {
            command.env_remove(key);
        }
        command.env(
            "JAVA_HOME",
            self.executable
                .parent()
                .and_then(Path::parent)
                .context("Missing JDK home")?,
        );
        command.args(agent).args(&self.vm_args);
        if !self.paths.modulepaths.is_empty() {
            command
                .arg("--module-path")
                .arg(std::env::join_paths(&self.paths.modulepaths)?);
        }
        if !self.paths.classpaths.is_empty() {
            command
                .arg("-cp")
                .arg(std::env::join_paths(&self.paths.classpaths)?);
        }
        if self.module_name.is_some() {
            command.arg("--module");
        }
        command.arg(self.entry_point()).args(&self.args);
        Ok(command)
    }
}

pub(crate) struct BootDebug {
    pub launch: Option<oneshot::Sender<(String, oneshot::Sender<Result<u32>>)>>,
    pub stop: async_channel::Sender<()>,
    pub reaped: async_channel::Receiver<()>,
}

pub(crate) struct BootRuntime {
    binding: Binding,
    module: String,
    main: String,
    source: PathBuf,
}

enum BuildWorkspace {}
impl lsp::request::Request for BuildWorkspace {
    type Params = Vec<bool>;
    type Result = i32;
    const METHOD: &'static str = "java/buildWorkspace";
}

impl BootRuntime {
    pub(crate) fn new(
        project: &Project,
        tree: WorktreeId,
        module: &str,
        main: &str,
        source: &Path,
        debug: bool,
        cx: &mut Context<Project>,
    ) -> Result<Self> {
        let binding = Binding::for_launch(project, tree, debug, cx)?;
        ensure!(catalog::class_name(main), "Invalid Spring Boot main class");
        binding.module(module)?;
        Ok(Self {
            binding,
            module: module.to_owned(),
            main: main.to_owned(),
            source: source.to_owned(),
        })
    }

    async fn paths(&self, compile: bool, cx: &mut AsyncApp) -> Result<Classpath> {
        self.binding.source(&self.module, &self.source, false, cx)?;
        if compile {
            if self.binding.require_tools {
                self.binding.build(&self.main, &self.module, cx).await?;
            } else {
                let status = self
                    .binding
                    .server(cx)?
                    .request::<BuildWorkspace>(vec![false], Duration::from_secs(90))
                    .await
                    .into_response()
                    .map_err(|_| anyhow::anyhow!("JDT LS could not build the application"))?;
                ensure!(
                    status == 1,
                    "Spring Boot build failed. Check Java diagnostics"
                );
            }
        }
        let paths = self
            .binding
            .classpath(&self.module, &self.source, false, cx)
            .await?;
        let roots = self
            .binding
            .project
            .read_with(cx, |project, cx| project.local_java_roots(cx))?;
        let root = self.binding.snapshot.root.clone();
        cx.background_spawn(async move {
            crate::spring::validate_boot_paths(
                &root,
                &roots,
                paths.classpaths.iter().chain(&paths.modulepaths),
            )?;
            Ok(paths)
        })
        .await
    }

    pub(crate) async fn java_args(&self, cx: &mut AsyncApp) -> Result<Vec<std::ffi::OsString>> {
        Self::arguments(&self.paths(true, cx).await?)
    }

    fn arguments(paths: &Classpath) -> Result<Vec<std::ffi::OsString>> {
        let mut args = Vec::new();
        if !paths.modulepaths.is_empty() {
            args.extend([
                "--module-path".into(),
                std::env::join_paths(&paths.modulepaths)?,
            ]);
        }
        if !paths.classpaths.is_empty() {
            args.extend(["-cp".into(), std::env::join_paths(&paths.classpaths)?]);
        }
        Ok(args)
    }

    pub(crate) async fn debug(
        self,
        session: Entity<Session>,
        executable: PathBuf,
        cwd: PathBuf,
        compile: bool,
        dashboard: BootDebug,
        cx: &mut AsyncApp,
    ) -> Result<(Task<Result<()>>, Vec<std::ffi::OsString>)> {
        let paths = self.paths(compile, cx).await?;
        // The adapter only supplies the ephemeral JDWP option. Keep exactly
        // the same classpath for the actual JVM and the adapter's source map.
        let arguments = Self::arguments(&paths)?;
        let binding = self.binding;
        let main = self.main;
        let module = self.module;
        let descriptor: Value = binding
            .command(
                "vscode.java.startDebugSession",
                vec![json!({"protocolVersion":2})],
                cx,
            )
            .await?;
        let connection = JavaConnection::parse(descriptor)?;
        let sources = binding
            .snapshot
            .modules()
            .flat_map(|module| &module.roots)
            .filter(|root| root.path.starts_with(&binding.snapshot.root))
            .map(|root| &root.path)
            .collect::<Vec<_>>();
        let configuration = json!({
            "type":"java","request":"launch","projectName":module,"mainClass":main,
            "javaExec":executable, "cwd":cwd, "classPaths":paths.classpaths,
            "modulePaths":paths.modulepaths, "sourcePaths":sources, "console":"integratedTerminal",
            "shortenCommandLine":"none",
        });
        let binary = DebugAdapterBinary {
            command: None,
            arguments: Vec::new(),
            envs: Default::default(),
            cwd: None,
            connection: Some(connection.tcp()),
            request_args: dap::StartDebuggingRequestArguments {
                configuration,
                request: dap::StartDebuggingRequestArgumentsRequest::Launch,
            },
        };
        let (worktree, store) = binding.project.read_with(cx, |project, cx| {
            (
                project.worktree_for_id(binding.tree, cx),
                project.dap_store(),
            )
        })?;
        let worktree = worktree.context("Spring Boot worktree closed")?;
        let java = JavaSession {
            scenario: scenario(
                main.clone(),
                json!({"request":"launch","mainClass":main,"projectName":module}),
            ),
            binding,
            application: None,
            dashboard: Some((
                dashboard,
                Box::new(Program {
                    module_name: None,
                    executable,
                    cwd,
                    main,
                    module,
                    paths,
                    args: Vec::new(),
                    vm_args: Vec::new(),
                    env: Default::default(),
                }),
            )),
            test: None,
            test_relation: None,
            child: None,
            reaped: None,
            connection: Some(connection),
        };
        session.update(cx, |session, cx| {
            ensure!(
                !session.is_terminated(),
                "Spring Boot debug session stopped"
            );
            session.java_session = Some(java);
            Ok((
                session.boot(binary, worktree, store.downgrade(), cx),
                arguments,
            ))
        })
    }
}

pub(crate) struct JavaSession {
    dashboard: Option<(BootDebug, Box<Program>)>,
    scenario: DebugScenario,
    binding: Binding,
    application: Option<PreparedJavaApplication>,
    test: Option<TestFork>,
    test_relation: Option<TestRelation>,
    child: Option<async_channel::Sender<()>>,
    reaped: Option<async_channel::Receiver<()>>,
    pub(super) connection: Option<JavaConnection>,
}

impl JavaSession {
    pub(crate) fn take_connection(&mut self) -> Option<JavaConnection> {
        self.connection.take()
    }

    pub(crate) fn current(&self, cx: &mut App) -> Result<()> {
        if self.child.is_none()
            && let Some(application) = &self.application
        {
            return application.before_launch(cx);
        }
        self.binding.project.update(cx, |project, cx| {
            self.binding.check(project, cx)?;
            ensure!(
                self.test_relation
                    .as_ref()
                    .is_none_or(|relation| relation.is_current(project, cx)),
                "The related test has changed. Analyze the method again"
            );
            if let Some(fork) = &self.test {
                ensure!(
                    project
                        .java_runs
                        .owner
                        .as_ref()
                        .is_some_and(|(_, id)| *id == fork.id)
                        && !fork.reaped.is_closed(),
                    "Java test run ended or changed"
                );
            }
            anyhow::Ok(())
        })??;
        Ok(())
    }

    pub(crate) fn verify_before_attach(&self, cx: &App) -> Option<Task<Result<()>>> {
        let fork = self.test.as_ref()?;
        let endpoint = fork.endpoint;
        let java = fork.java.clone();
        let module = fork.module.clone();
        Some(cx.background_spawn(async move {
            let (group, port) = endpoint.context("Missing test listener")?;
            crate::maven::test_run::recheck_test_listener(group, port, java, module).await
        }))
    }

    pub(crate) fn test_ended(&mut self) {
        // A normally exited fork still needs Maven to flush the reports.
        if let Some(fork) = self.test.take()
            && fork.cancel.try_send(true).is_err()
        {
            log::debug!("Maven test already finished");
        }
    }

    pub(crate) fn dashboard_request(
        &mut self,
        request: &Value,
        cx: &App,
    ) -> Option<Task<Result<u32>>> {
        let (dashboard, program) = self.dashboard.as_mut()?;
        let pending = dashboard.launch.take();
        let listener = program.listener(request).map(str::to_owned);
        Some(cx.background_spawn(async move {
            let (respond, pid) = oneshot::channel();
            pending
                .context("Spring Boot process was already started")?
                .send((listener?, respond))
                .map_err(|_| anyhow::anyhow!("Spring Boot launch cancelled"))?;
            pid.await.context("Spring Boot launch interrupted")?
        }))
    }

    pub(crate) fn end(&mut self) -> Option<async_channel::Receiver<()>> {
        self.application = None;
        if let Some((dashboard, _)) = self.dashboard.as_mut() {
            dashboard.launch.take();
            dashboard.stop.close();
            return Some(dashboard.reaped.clone());
        }
        if let Some(child) = self.child.take() {
            child.close();
        }
        let test = self.test.take().map(|fork| fork.reaped);
        self.reaped.take().or(test)
    }

    pub(crate) fn application(&self) -> Option<&PreparedJavaApplication> {
        self.application.as_ref()
    }

    pub(crate) fn launch(
        &mut self,
        checked: &PreparedJavaApplication,
        request: &Value,
        console: UnboundedSender<String>,
        session: WeakEntity<Session>,
        cx: &mut App,
    ) -> Result<u32> {
        self.current(cx)?;
        ensure!(self.child.is_none(), "Java target is already running");
        let application = self
            .application
            .as_ref()
            .context("Java attach cannot launch a process")?;
        ensure!(
            Arc::ptr_eq(application.program(), checked.program()),
            "Java debug session changed during launch"
        );
        let command = checked.program().command(request)?;
        let (mut child, pid) = spawn(command)?;
        let (cancel, stop) = async_channel::bounded(1);
        self.child = Some(cancel);
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        for pipe in [
            stdout.map(|stream| Box::new(stream) as Box<dyn AsyncRead + Send + Unpin>),
            stderr.map(|stream| Box::new(stream) as Box<dyn AsyncRead + Send + Unpin>),
        ]
        .into_iter()
        .flatten()
        {
            let console = console.clone();
            cx.background_spawn(async move { send_output(pipe, console).await })
                .detach_and_log_err(cx);
        }
        let (done, wait) = async_channel::bounded::<()>(1);
        self.reaped = Some(wait);
        let child = OwnedJvm(child);
        let status = cx.background_spawn(async move {
            let result = reap(child, stop).await;
            done.close();
            result
        });
        cx.spawn(async move |cx| {
            let result = status.await;
            if let Some(session) = session.upgrade() {
                session.update(cx, |session, cx| {
                    if !session.is_terminated() {
                        if let Ok(Some(status)) = &result {
                            console
                                .unbounded_send(format!("Java exited ({status})\n"))
                                .log_err();
                        }
                        session
                            .end_session(SessionEndReason::AdapterTerminated, cx)
                            .detach();
                    }
                });
            }
            result.map(|_| ())
        })
        .detach_and_log_err(cx);
        Ok(pid)
    }
}

use util::ResultExt as _;

fn spawn(command: std::process::Command) -> Result<(Child, u32)> {
    let child = Child::spawn(command, Stdio::null(), Stdio::piped(), Stdio::piped())
        .map_err(|_| anyhow::anyhow!("Unable to launch the selected Java runtime"))?;
    let id = child.id();
    Ok((child, id))
}

// If the executor is torn down before it can poll the cancellation channel,
// the last owner still has a real child handle. Never use a PID sent by DAP.
struct OwnedJvm(Child);
impl Drop for OwnedJvm {
    fn drop(&mut self) {
        if self.0.try_status().is_ok_and(|exit| exit.is_none()) {
            self.0.kill().log_err();
        }
    }
}

async fn reap(
    mut owned: OwnedJvm,
    stop: async_channel::Receiver<()>,
) -> Result<Option<std::process::ExitStatus>> {
    let child = &mut owned.0;
    let exit = futures::select_biased! {
        exit=child.status().fuse()=>Some(exit?),
        _=stop.recv().fuse()=>None,
    };
    if exit.is_none() && child.try_status()?.is_none() {
        child.kill()?;
        child.status().await?;
    }
    Ok(exit)
}

async fn send_output(
    mut pipe: impl AsyncRead + Unpin,
    console: UnboundedSender<String>,
) -> Result<()> {
    let mut chunk = [0u8; 8192];
    loop {
        let n = pipe.read(&mut chunk).await?;
        if n == 0
            || console
                .unbounded_send(String::from_utf8_lossy(&chunk[..n]).into_owned())
                .is_err()
        {
            return Ok(());
        }
    }
}

impl Binding {
    async fn build(&self, main: &str, module: &str, cx: &mut AsyncApp) -> Result<()> {
        let arguments = json!({"mainClass":main,"projectName":module,"isFullBuild":false});
        let status: i32 = self
            .command(
                "vscode.java.buildWorkspace",
                vec![json!(arguments.to_string())],
                cx,
            )
            .await?;
        ensure!(
            status == 1,
            "Java build failed or was cancelled. Check project diagnostics"
        );
        Ok(())
    }
}

pub(crate) async fn prepare(
    project: Entity<Project>,
    tree: WorktreeId,
    label: String,
    binary: &mut DebugAdapterBinary,
    test_relation: Option<TestRelation>,
    cx: &mut AsyncApp,
) -> Result<JavaSession> {
    let binding = project.update(cx, |project, cx| Binding::new(project, tree, cx))?;
    let scenario = scenario(label.clone(), binary.request_args.configuration.clone());
    let config = Configuration::parse(binary.request_args.configuration.take())?;
    if let Some(relation) = &test_relation {
        ensure!(
            config
                .project_name
                .as_deref()
                .zip(config.test.as_ref())
                .is_some_and(|(module, spec)| {
                    relation.matches_selection(binding.version, module, spec)
                })
                && project.read_with(cx, |project, cx| relation.is_current(project, cx)),
            "The related test has changed. Analyze the method again"
        );
    }
    let mut application = None;
    let mut test = None;
    let configuration = if config.main_class.is_some() {
        let stop_on_entry = config.stop_on_entry;
        let prepared = application::prepare_application(&binding, label, config, cx).await?;
        let request = prepared.debug_arguments(stop_on_entry);
        application = Some(prepared);
        request
    } else {
        let source_paths = binding
            .snapshot
            .modules()
            .flat_map(|module| &module.roots)
            .filter(|root| root.path.starts_with(&binding.snapshot.root))
            .map(|root| &root.path)
            .collect::<Vec<_>>();
        let module = config.project_name.context("Missing Java project")?;
        binding.module(&module)?;
        let port = if let Some(spec) = config.test {
            let catalog = JavaCatalog::discover(binding.clone(), cx).await?;
            let mut fork = match &test_relation {
                Some(relation) => {
                    catalog
                        .start_with_relation(
                            module.clone(),
                            spec,
                            label,
                            true,
                            Some(relation.clone()),
                            cx,
                        )
                        .await?
                }
                None => catalog.start(module.clone(), spec, label, true, cx).await?,
            }
            .context("Missing test process")?;
            let endpoint = futures::select_biased! {
                port=fork.ready.recv().fuse()=>port.context("Maven did not start a test debugger. Check Maven Console")?,
                _=cx.background_executor().timer(Duration::from_secs(180)).fuse()=>anyhow::bail!("Timed out waiting for the test JVM"),
            };
            fork.endpoint = Some(endpoint);
            test = Some(fork);
            endpoint.1
        } else {
            config.port.context("Missing JDWP port")?
        };
        binary.request_args.request = dap::StartDebuggingRequestArgumentsRequest::Attach;
        json!({"type":"java","request":"attach","projectName":module,"sourcePaths":source_paths,"hostName":"127.0.0.1","port":port,"timeout":10000})
    };
    let descriptor: Value = binding
        .command(
            "vscode.java.startDebugSession",
            vec![json!({"protocolVersion":2})],
            cx,
        )
        .await?;
    let connection = JavaConnection::parse(descriptor)?;
    binary.connection = Some(connection.tcp());
    binary.request_args.configuration = configuration;
    Ok(JavaSession {
        dashboard: None,
        scenario,
        binding,
        application,
        test,
        test_relation,
        child: None,
        reaped: None,
        connection: Some(connection),
    })
}

enum Redefine {}
impl dap::requests::Request for Redefine {
    const COMMAND: &'static str = "redefineClasses";
    type Arguments = Value;
    type Response = Value;
}

impl Session {
    pub fn java_test_relation(&self) -> Option<&TestRelation> {
        self.java_session.as_ref()?.test_relation.as_ref()
    }

    pub fn java_scenario(&self) -> Option<&DebugScenario> {
        self.java_session
            .as_ref()
            .filter(|session| session.dashboard.is_none())
            .map(|session| &session.scenario)
    }

    pub fn java_hot_replace(&self, cx: &mut Context<Self>) -> Task<Result<Vec<String>>> {
        let Some(session) = &self.java_session else {
            return Task::ready(Err(anyhow::anyhow!("Start a local Java session first")));
        };
        let program = session
            .application
            .as_ref()
            .map(|application| application.program().as_ref())
            .or_else(|| {
                session
                    .dashboard
                    .as_ref()
                    .map(|(_, program)| program.as_ref())
            });
        let Some(program) = program else {
            return Task::ready(Err(anyhow::anyhow!(
                "Hot replacement is disabled for attached JVMs"
            )));
        };
        let binding = session.binding.clone();
        let main = program.main.clone();
        let module = program.module.clone();
        let client = self.adapter_client();
        cx.spawn(async move |session, cx| {
            let client = client.context("No active Java debug adapter")?;
            binding.build(&main, &module, cx).await?;
            ensure!(
                session.read_with(cx, |session, _| !session.is_terminated())?,
                "Java debug session ended"
            );
            let response = client.request::<Redefine>(json!({})).await.map_err(|_| {
                anyhow::anyhow!(
                    "This JVM cannot replace the selected changes. Restart the application"
                )
            })?;
            serde_json::from_value(response["changedClasses"].clone())
                .context("Java adapter did not report changed classes")
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn java_application_version_is_portable_and_only_for_launch() {
        for request in [
            json!({"request":"launch","mainClass":"p.App","jdkVersion":7}),
            json!({"request":"launch","mainClass":"p.App","jdkVersion":"/repo/java"}),
            json!({"request":"launch","mainClass":"p.App","moduleDirectory":"../other"}),
            json!({"request":"attach","projectName":"p","port":5005,"jdkVersion":17}),
        ] {
            assert!(Configuration::parse(request).is_err());
        }
        let config = Configuration::parse(json!({
            "request":"launch","mainClass":"p.App","moduleDirectory":".","jdkVersion":21
        }))
        .expect("versioned runtime");
        assert_eq!(config.jdk_version, Some(21));
    }

    #[test]
    fn java_debug_test_configuration_cannot_supply_review_evidence() {
        let original = json!({
            "request":"launch", "projectName":"orders",
            "test":{"scope":"method","names":["shop.OrderTest#direct"]}
        });
        assert!(validate_scenario(&scenario("test".into(), original.clone())).is_ok());
        for key in ["testRelation", "relation", "proof"] {
            let mut forged = original.clone();
            forged[key] = json!({"module":"orders"});
            assert!(validate_scenario(&scenario("test".into(), forged)).is_err());
            let mut forged = original.clone();
            forged["test"][key] = json!({"module":"orders"});
            assert!(validate_scenario(&scenario("test".into(), forged)).is_err());
        }
    }

    #[test]
    fn java_configuration_requires_explicit_local_attachment_and_no_shell() {
        let attach = json!({"request":"attach","projectName":"orders","port":5005});
        let make = |value| scenario("Orders".into(), value);
        assert_eq!(
            validate_scenario(&make(attach.clone())).ok(),
            Some(Some(5005))
        );
        for (key, value) in [
            ("hostName", json!("example.invalid")),
            ("port", json!(0)),
            ("processId", json!(1234)),
            ("javaExec", json!("/external/java")),
            ("mainClass", json!("Main")),
            ("env", json!({"flag":"value"})),
        ] {
            let mut config = attach.clone();
            config[key] = value;
            assert!(validate_scenario(&make(config)).is_err());
        }
        for config in [
            json!({"request":"launch","mainClass":"p.App","classPaths":["unverified"]}),
            json!({"request":"launch","mainClass":"p.App","vmArgs":["-agentlib:jdwp=server=y"]}),
            json!({"request":"launch","mainClass":"p.App","env":{"JAVA_TOOL_OPTIONS":"-agentlib:test"}}),
            json!({"request":"launch","mainClass":"p.App","test":{"scope":"module"}}),
        ] {
            assert!(validate_scenario(&make(config)).is_err());
        }
        let mut external = make(attach);
        external.tcp_connection = Some(task::TcpArgumentsTemplate {
            host: None,
            port: Some(1234),
            timeout: None,
        });
        assert!(validate_scenario(&external).is_err());
    }

    #[test]
    fn java_terminal_reconstructs_the_program_instead_of_executing_remote_argv() -> Result<()> {
        let root = PathBuf::from(util::path!("/workspace"));
        let executable = PathBuf::from(util::path!("/sdk/bin/java"));
        let paths = Classpath {
            project_root: lsp::Uri::from_file_path(&root).ok().context("uri")?,
            classpaths: vec![root.join("classes")],
            modulepaths: Vec::new(),
        };
        let program = Program {
            cwd: root.clone(),
            executable: executable.clone(),
            main: "p.App".into(),
            module: "p".into(),
            module_name: None,
            paths,
            args: vec!["two words".into()],
            vm_args: Vec::new(),
            env: Default::default(),
        };
        let normal = program.jvm_command(None)?;
        let arguments = normal.get_args().collect::<Vec<_>>();
        assert_eq!(
            arguments.last().copied(),
            Some(std::ffi::OsStr::new("two words"))
        );
        assert!(
            !arguments
                .iter()
                .any(|arg| arg.to_string_lossy().contains("jdwp"))
        );
        let mut request = json!({"kind":"integrated","cwd":root,"args":[executable,"-agentlib:jdwp=transport=dt_socket,server=n,suspend=y,address=127.0.0.1:5050","-jar","other.jar"],"env":{"UNEXPECTED":"data"}});
        let command = program.command(&request)?;
        let args = command
            .get_args()
            .map(|arg| arg.to_string_lossy())
            .collect::<Vec<_>>();
        assert!(args.iter().any(|value| value == "two words"));
        assert!(!args.iter().any(|value| value == "other.jar"));
        assert!(!command.get_envs().any(|(key, _)| key == "UNEXPECTED"));
        for endpoint in [
            "0.0.0.0:5",
            "127.0.0.1:0",
            "localhost:12,other=x",
            "127.0.0.1:65536",
            "elsewhere:123",
        ] {
            request["args"][1] = json!(format!(
                "-agentlib:jdwp=transport=dt_socket,server=n,suspend=y,address={endpoint}"
            ));
            assert!(program.command(&request).is_err());
        }
        Ok(())
    }
}
