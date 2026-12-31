use super::{
    MavenModel, model,
    test_run::{TestReport, TestRequest, junit::Bridge},
};
use crate::java_runtime::{
    JdkInstallation, JdkRole, check_compatibility, inspect_jdk, resolve_jdk,
};
use anyhow::{Context as _, Result, anyhow, bail, ensure};
use async_channel::{Receiver, Sender};
use collections::HashMap;
use futures::{AsyncRead, AsyncReadExt as _, FutureExt as _};
use gpui::BackgroundExecutor;
use regex::Regex;
use settings::{MavenChecksums, MavenFailure, MavenOutput, MavenSettingsContent};
use std::{
    collections::BTreeMap,
    env,
    ffi::OsString,
    fs,
    io::Read as _,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{Arc, LazyLock},
    time::Duration,
};
use util::process::Child;

pub(super) const MVN: &str = if cfg!(windows) { "mvn.cmd" } else { "mvn" };
pub(super) const WRAPPER: &str = if cfg!(windows) { "mvnw.cmd" } else { "mvnw" };
const REPORT_LIMIT: u64 = 64 * 1024 * 1024;

pub(super) enum Operation {
    Import,
    Analyze {
        base: Arc<MavenModel>,
    },
    Describe {
        plugin: String,
        base: Arc<MavenModel>,
    },
    Run {
        module: Option<String>,
        goals: Vec<String>,
    },
    Tests {
        module: String,
        request: TestRequest,
    },
}

pub(super) enum Completion {
    Done,
    Model(Arc<MavenModel>),
    Tests(TestReport),
}

pub(super) enum Output {
    Repository(PathBuf),
    Launcher(String),
    Version(String),
    Java(String),
    Line(String),
    Usage(Arc<super::usage::UsageReport>),
    ValidateTests(Sender<Result<()>>),
    TestReady((u32, u16)),
    Finished(
        Result<Completion>,
        Option<Box<crate::build_snapshot::Publication>>,
    ),
}

pub(super) struct Request {
    pub worktree: Arc<Path>,
    pub directory: PathBuf,
    pub config: MavenSettingsContent,
    pub java: settings::JdkSettingsContent,
    pub excluded_roots: Vec<PathBuf>,
    pub offline: bool,
    pub profiles: BTreeMap<String, bool>,
    pub operation: Operation,
}

pub(super) fn identifier(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 256
        && !value.starts_with('-')
        && value
            .bytes()
            .all(|ch| ch.is_ascii_alphanumeric() || b"._-".contains(&ch))
        && value != "."
        && value != ".."
}

pub(super) fn goals(input: &str) -> Result<Vec<String>> {
    ensure!(
        input.len() <= 2048 && !input.chars().any(char::is_control),
        "Invalid Maven goal"
    );
    let goals = input
        .split_whitespace()
        .map(str::to_owned)
        .collect::<Vec<_>>();
    ensure!(
        !goals.is_empty()
            && goals.len() <= 16
            && goals.iter().all(|goal| {
                (1..=4).contains(&goal.split(':').count()) && goal.split(':').all(identifier)
            }),
        "Enter Maven phases or plugin goals without command-line options"
    );
    Ok(goals)
}

pub(super) fn configured_path(value: &str) -> Result<PathBuf> {
    let path = Path::new(value);
    let path = if let Ok(relative) = path.strip_prefix("~") {
        paths::home_dir().join(relative)
    } else {
        path.to_path_buf()
    };
    ensure!(
        path.is_absolute() && !value.chars().any(char::is_control),
        "Maven paths must be absolute or start with ~/"
    );
    #[cfg(windows)]
    ensure!(
        !value.contains(['%', '!', '"', '&', '|', '^', '<', '>']),
        "Unsupported character in Maven path"
    );
    Ok(path)
}

pub(super) fn local_file(path: &Path, root: &Path) -> Result<()> {
    let actual = path
        .canonicalize()
        .map_err(|_| anyhow!("Maven project file is missing or inaccessible"))?;
    ensure!(
        actual.starts_with(root) && path.symlink_metadata().is_ok_and(|info| info.is_file()),
        "Maven project files and launchers must stay inside the trusted worktree"
    );
    Ok(())
}

pub(super) fn read_regular(path: &Path, limit: u64) -> Result<String> {
    let metadata = path
        .symlink_metadata()
        .map_err(|_| anyhow!("Maven did not produce the expected report"))?;
    ensure!(
        metadata.is_file() && metadata.len() <= limit,
        "Invalid or oversized Maven report"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        ensure!(metadata.nlink() == 1, "Unexpected Maven report link");
    }
    let file = fs::File::open(path).map_err(|_| anyhow!("Cannot open Maven report"))?;
    let mut text = String::new();
    file.take(limit + 1)
        .read_to_string(&mut text)
        .map_err(|_| anyhow!("Cannot read Maven report as UTF-8"))?;
    ensure!(text.len() as u64 <= limit, "Oversized Maven report");
    Ok(text)
}

// -o is parsed by Maven after the Wrapper has bootstrapped. Never start a
// network bootstrap in offline mode, even for an otherwise trusted project.
fn offline_distribution(
    properties: &Path,
    root: &Path,
    environment: &HashMap<String, String>,
) -> Result<Option<PathBuf>> {
    local_file(properties, root)?;
    let content = read_regular(properties, 64 * 1024)?;
    for key in ["distributionUrl", "distributionType"] {
        ensure!(
            content
                .lines()
                .filter(|line| line.trim_start().starts_with(key))
                .count()
                <= 1,
            "Ambiguous Maven Wrapper configuration"
        );
    }
    let value = |key: &str| {
        content
            .lines()
            .filter_map(|line| line.trim().split_once('='))
            .find(|(name, _)| name.trim() == key)
            .map(|(_, value)| value.trim())
    };
    let distribution = value("distributionUrl")
        .context("Wrapper has no distributionUrl")?
        .replace("\\:", ":");
    let uri =
        url::Url::parse(&distribution).map_err(|_| anyhow!("Invalid Wrapper distribution URL"))?;
    if uri.scheme() == "file"
        && uri.host_str().is_none()
        && value("distributionType") == Some("only-script")
        && !environment.contains_key("MVNW_REPOURL")
        && env::var_os("MVNW_REPOURL").is_none()
    {
        return Ok(None);
    }
    let name = uri
        .path_segments()
        .and_then(|mut parts| parts.next_back())
        .and_then(|name| name.strip_suffix(".zip"))
        .filter(|name| identifier(name))
        .context("Use an installed Maven home for this offline Wrapper")?;
    let home = environment
        .get("MAVEN_USER_HOME")
        .map(PathBuf::from)
        .or_else(|| env::var_os("MAVEN_USER_HOME").map(PathBuf::from))
        .unwrap_or_else(|| paths::home_dir().join(".m2"));
    let cache = home.join("wrapper/dists");
    for dir in [name, name.trim_end_matches("-bin")] {
        let Ok(entries) = fs::read_dir(cache.join(dir)) else {
            continue;
        };
        for entry in entries.flatten().take(256) {
            let directory = entry.path();
            if entry.file_type().is_ok_and(|kind| kind.is_dir())
                && read_regular(&directory.join("mvnw.url"), 16 * 1024)
                    .is_ok_and(|text| text.trim() == distribution)
                && directory.join("bin").join(MVN).is_file()
            {
                return Ok(Some(directory.join("bin").join(MVN)));
            }
        }
    }
    bail!(
        "Wrapper distribution unavailable offline. Sync online once or select an installed Maven home and disable the Wrapper"
    )
}

pub(super) fn visible(level: MavenOutput, line: &str) -> bool {
    let error = line.starts_with("[ERROR]") || line.starts_with("[FATAL]");
    match level {
        MavenOutput::Debug => true,
        MavenOutput::Info => !line.starts_with("[DEBUG]"),
        MavenOutput::Warn => error || line.starts_with("[WARN"),
        MavenOutput::Error => error,
        MavenOutput::Fatal => line.starts_with("[FATAL]"),
        MavenOutput::Disabled => false,
    }
}

impl Request {
    pub(super) fn launcher(
        &self,
        environment: &HashMap<String, String>,
    ) -> Result<(PathBuf, &'static str)> {
        let root = self
            .worktree
            .canonicalize()
            .map_err(|_| anyhow!("Maven worktree unavailable"))?;
        let directory = self
            .directory
            .canonicalize()
            .map_err(|_| anyhow!("Maven project directory unavailable"))?;
        ensure!(
            directory.starts_with(&root),
            "Maven project outside the trusted worktree"
        );
        local_file(&directory.join("pom.xml"), &root)?;
        if self.config.use_wrapper.unwrap_or(true) || self.config.require_wrapper == Some(true) {
            for ancestor in directory
                .ancestors()
                .take_while(|path| path.starts_with(&root))
            {
                let wrapper = ancestor.join(WRAPPER);
                let properties = ancestor.join(".mvn/wrapper/maven-wrapper.properties");
                if wrapper.symlink_metadata().is_err() {
                    ensure!(
                        !properties.exists(),
                        "Wrapper properties found but the launcher is missing"
                    );
                    continue;
                }
                local_file(&wrapper, &root)?;
                if self.offline
                    && let Some(cached) = offline_distribution(&properties, &root, environment)?
                {
                    return Ok((cached, "Wrapper cache"));
                }
                return Ok((wrapper, WRAPPER));
            }
        }
        self.installed_launcher(environment)
    }

    pub(super) fn installed_launcher(
        &self,
        environment: &HashMap<String, String>,
    ) -> Result<(PathBuf, &'static str)> {
        ensure!(
            self.config.require_wrapper != Some(true),
            "Maven Wrapper is required but missing"
        );
        let path = if let Some(home) = &self.config.home {
            configured_path(home)?.join("bin").join(MVN)
        } else {
            super::environment::system_launcher(environment, &self.excluded_roots).ok_or_else(
                || anyhow!("Maven not found. Configure maven.home or add a Maven Wrapper"),
            )?
        };
        let launcher = path
            .canonicalize()
            .map_err(|_| anyhow!("Maven home has no usable bin/mvn launcher"))?;
        ensure!(
            launcher.is_file()
                && !self.excluded_roots.iter().any(|root| launcher
                    .starts_with(root.canonicalize().unwrap_or_else(|_| root.clone()))),
            "Choose a Maven installation outside the project"
        );
        Ok((launcher, MVN))
    }

    pub(super) fn selected_jdk(
        &self,
        role: JdkRole,
        fallback: Option<&str>,
    ) -> Result<Option<JdkInstallation>> {
        let selection = resolve_jdk(&self.java, &self.worktree, None, role, None);
        let home = match selection.home {
            Some(home) if !selection.inherited => home,
            _ => match fallback {
                Some(home) => configured_path(home)?,
                None => return Ok(None),
            },
        };
        let jdk = inspect_jdk(&home, &self.excluded_roots)
            .with_context(|| format!("Invalid {} JDK at {}", role.key(), home.display()))?;
        // Maven on Windows runs through a batch launcher. Apply the same argument
        // restrictions after resolving aliases as for the legacy Maven settings.
        configured_path(jdk.home.to_str().context("Invalid JDK directory")?)?;
        check_compatibility(&jdk, role, selection.language_level)?;
        Ok(Some(jdk))
    }

    pub(super) fn toolchains(&self) -> Result<Option<tempfile::NamedTempFile>> {
        use std::io::Write as _;
        let Some(jdk) = self.selected_jdk(JdkRole::MavenToolchain, None)? else {
            return Ok(None);
        };
        let path = jdk.home.to_str().context("Invalid Maven toolchain path")?;
        let mut file = tempfile::Builder::new()
            .prefix("luma-toolchains-")
            .suffix(".xml")
            .tempfile()?;
        let version = if jdk.major == 8 {
            "1.8".to_string()
        } else {
            jdk.major.to_string()
        };
        write!(
            file,
            "<toolchains><toolchain><type>jdk</type><provides><version>{version}</version><vendor>{}</vendor></provides><configuration><jdkHome>{}</jdkHome></configuration></toolchain></toolchains>",
            quick_xml::escape::escape(&jdk.vendor),
            quick_xml::escape::escape(path)
        )?;
        file.flush()?;
        Ok(Some(file))
    }

    pub(super) fn command(
        &self,
        environment: &HashMap<String, String>,
        toolchains: Option<&Path>,
    ) -> Result<(Command, &'static str)> {
        let (launcher, label) = self.launcher(environment)?;
        let mut command = util::command::new_std_command(launcher);
        command.current_dir(&self.directory).envs(environment);
        let (role, fallback) = match self.operation {
            Operation::Import | Operation::Describe { .. } => (
                JdkRole::MavenImporter,
                self.config.importer_java_home.as_deref(),
            ),
            Operation::Run { .. } | Operation::Analyze { .. } | Operation::Tests { .. } => (
                JdkRole::MavenRunner,
                self.config.runner_java_home.as_deref(),
            ),
        };
        if let Some(jdk) = self.selected_jdk(role, fallback)? {
            let home = jdk.home;
            let bin = home.join("bin");
            let path = environment
                .get("PATH")
                .map(OsString::from)
                .or_else(|| env::var_os("PATH"))
                .unwrap_or_default();
            let path = env::join_paths(std::iter::once(bin).chain(env::split_paths(&path)))
                .context("Invalid Maven JDK path")?;
            command.env("JAVA_HOME", home).env("PATH", path);
        }
        command.args(["-B", "-ntp", "-V", "-Dstyle.color=never", "-f", "pom.xml"]);
        if let Some(path) = toolchains {
            command.arg("-t").arg(path);
        }
        if matches!(
            self.operation,
            Operation::Run { .. } | Operation::Analyze { .. } | Operation::Tests { .. }
        ) && let Some(jdk) = self.selected_jdk(JdkRole::Compiler, None)?
        {
            let mut option = OsString::from("-Dmaven.compiler.executable=");
            option.push(
                jdk.home
                    .join("bin")
                    .join(format!("javac{}", env::consts::EXE_SUFFIX)),
            );
            command.arg("-Dmaven.compiler.fork=true").arg(option);
        }
        if self.offline {
            command.arg("-o");
        } else if self.config.update_snapshots == Some(true) {
            command.arg("-U");
        }
        if self.config.print_errors == Some(true) {
            command.arg("-e");
        }
        if self.config.output_level == Some(MavenOutput::Debug) {
            command.arg("-X");
        }
        match self.config.checksum_policy.unwrap_or_default() {
            MavenChecksums::Default => {}
            MavenChecksums::Strict => {
                command.arg("-C");
            }
            MavenChecksums::Warn => {
                command.arg("-c");
            }
        }
        if let Operation::Run { module, .. } = &self.operation {
            if self.config.recursive == Some(false) && module.is_none() {
                command.arg("-N");
            }
            match self.config.failure_mode.unwrap_or_default() {
                MavenFailure::Default => {}
                MavenFailure::FailFast => {
                    command.arg("-ff");
                }
                MavenFailure::FailAtEnd => {
                    command.arg("-fae");
                }
                MavenFailure::FailNever => {
                    command.arg("-fn");
                }
            }
            if let Some(threads) = &self.config.threads {
                ensure!(
                    super::environment::valid_threads(threads),
                    "Invalid Maven thread count. Use 4, 1C or 1.5C"
                );
                command.arg(format!("-T{threads}"));
            }
        }
        // Maven's launcher otherwise searches for .mvn above the trusted worktree.
        let base = super::environment::project_base(&self.directory, &self.worktree)?;
        let directory = base.join(".mvn");
        if self.config.use_maven_config == Some(false)
            && directory.join("maven.config").try_exists()?
        {
            ensure!(
                label == MVN
                    && !directory.join("jvm.config").exists()
                    && !directory.join("extensions.xml").exists(),
                "Cannot isolate maven.config with a Wrapper, jvm.config or extensions.xml. Enable project configuration or select an installed Maven"
            );
            let home = Path::new(command.get_program())
                .parent()
                .and_then(Path::parent)
                .context("Invalid Maven launcher")?;
            ensure!(
                !home.join(".mvn").try_exists()?
                    && super::environment::version(home)
                        .is_some_and(|version| version.starts_with("3.")),
                "Disabling maven.config requires an installed Apache Maven 3 distribution"
            );
            // get_program borrows the same command that env needs to mutate.
            let launcher_base = home.to_path_buf();
            command.env("MAVEN_BASEDIR", launcher_base);
        } else {
            command.env("MAVEN_BASEDIR", base);
        }
        for (flag, path) in [
            ("-gs", &self.config.global_settings),
            ("-s", &self.config.settings),
            ("-gt", &self.config.global_toolchains),
            ("-t", &self.config.toolchains),
        ] {
            if flag == "-t" && toolchains.is_some() {
                continue;
            }
            if let Some(path) = path {
                let path = configured_path(path)?;
                ensure!(
                    path.is_file(),
                    "Maven configuration file for {flag} is missing"
                );
                command.arg(flag).arg(path);
            }
        }
        if let Some(path) = &self.config.local_repository {
            let mut option = OsString::from("-Dmaven.repo.local=");
            option.push(configured_path(path)?);
            command.arg(option);
        }
        if !self.profiles.is_empty() {
            let mut values = Vec::new();
            for (profile, active) in &self.profiles {
                ensure!(identifier(profile), "Invalid Maven profile ID");
                values.push(if *active {
                    profile.clone()
                } else {
                    format!("!{profile}")
                });
            }
            command.arg(format!("-P{}", values.join(",")));
        }
        Ok((command, label))
    }

    pub(super) async fn execute(
        mut self,
        environment: HashMap<String, String>,
        output: &Sender<Output>,
        cancelled: &Receiver<()>,
        executor: &BackgroundExecutor,
    ) -> Result<Completion> {
        self.apply_project_offline();
        let toolchains = self.toolchains()?;
        let toolchains_path = toolchains.as_ref().map(|file| file.path());
        let (mut command, launcher) = self.command(&environment, toolchains_path)?;
        if matches!(self.operation, Operation::Import) {
            let home = (launcher != WRAPPER)
                .then(|| super::environment::installation_home(Path::new(command.get_program())))
                .flatten();
            let mut preview = super::environment::Preview::default();
            preview.resolve_paths(
                &self.config,
                &self.directory,
                &self.worktree,
                home.as_deref(),
            );
            if let Some(repository) = preview.paths.remove("maven.local_repository") {
                output
                    .send(Output::Repository(repository))
                    .await
                    .map_err(|_| anyhow!("Maven console closed"))?;
            }
        }
        output
            .send(Output::Launcher(launcher.to_owned()))
            .await
            .map_err(|_| anyhow!("Maven console closed"))?;
        if let Operation::Analyze { base } = &self.operation {
            // test-compile makes sibling reactor outputs available without installing them.
            // A single Maven thread keeps the per-goal output associated with its module.
            command.args([
                "-T1",
                "test-compile",
                "org.apache.maven.plugins:maven-dependency-plugin:3.8.1:analyze-only",
                "-Dverbose",
            ]);
            let mut collector = super::usage::Collector::new(base);
            run_collecting(
                command,
                output,
                cancelled,
                executor,
                Duration::from_secs(3600),
                Some(&mut collector),
                None,
            )
            .await?;
            let report = collector.finish(base)?;
            output
                .send(Output::Usage(Arc::new(report)))
                .await
                .map_err(|_| anyhow!("Maven console closed"))?;
            return Ok(Completion::Done);
        }
        if let Operation::Tests { request, module } = &self.operation {
            let reports = request.prepare(&mut command, module, &self)?;
            let precise = request.retry().is_some();
            let bridge = if request.platform.is_some() {
                let prepare = Bridge::prepare(request, &self.excluded_roots, |compiler| {
                    run(
                        compiler,
                        output,
                        cancelled,
                        executor,
                        Duration::from_secs(45),
                    )
                });
                match prepare.await {
                    Ok(bridge) => Some(bridge),
                    Err(_) if cancelled.is_closed() => bail!("Maven operation cancelled"),
                    Err(_) if precise => {
                        bail!("Cannot prepare the JUnit Platform runner. Run the method again.")
                    }
                    Err(_) => {
                        log::debug!(
                            "JUnit node capture unavailable; retaining Maven method coverage"
                        );
                        None
                    }
                }
            } else {
                None
            };
            if let Some(bridge) = &bridge
                && !precise
            {
                let mut option = OsString::from("-Dmaven.test.additionalClasspath=");
                option.push(bridge.directory());
                command.arg(option);
            }
            // Environment, tool validation and preparation may outlive the original grant.
            validate_tests(output).await?;
            let status = run_collecting(
                command,
                output,
                cancelled,
                executor,
                Duration::from_secs(3600),
                None,
                request.debug_port.map(|_| request),
            )
            .await;
            if cancelled.is_closed() {
                status?;
                bail!("Maven operation cancelled");
            }
            if precise {
                status?;
                let bridge = bridge.context("Missing JUnit Platform runner")?;
                let mut command = bridge.launch(request, &self.excluded_roots)?;
                command.envs(&environment);
                let home = request
                    .java
                    .ancestors()
                    .nth(2)
                    .context("Missing test JDK")?;
                command.env("JAVA_HOME", home);
                validate_tests(output).await?;
                let result = run(
                    command,
                    output,
                    cancelled,
                    executor,
                    Duration::from_secs(3600),
                )
                .await;
                ensure!(!cancelled.is_closed(), "Maven operation cancelled");
                result.context("JUnit Platform could not complete the selected invocations.")?;
                return Ok(Completion::Tests(bridge.selected_report(request)?));
            }
            let mut report = reports.finish(status);
            if report.complete
                && report.outcome() == super::test_run::TestOutcome::Failed
                && let Some(bridge) = bridge
            {
                match bridge.observe(request, &report, &self.excluded_roots) {
                    Ok(retry) => report.retry = retry,
                    Err(_) => {
                        log::debug!("JUnit identities could not be matched to this Maven run")
                    }
                }
            }
            return Ok(Completion::Tests(report));
        }
        if let Operation::Run { module, goals } = &self.operation {
            if self.config.skip_tests == Some(true) {
                command.arg("-DskipTests");
            }
            if let Some(module) = module {
                ensure!(
                    module.split(':').count() == 2 && module.split(':').all(identifier),
                    "Invalid Maven module selector"
                );
                command.args(["-pl", module, "-am"]);
            }
            command.args(goals);
            run(
                command,
                output,
                cancelled,
                executor,
                Duration::from_secs(60 * 60),
            )
            .await?;
            return Ok(Completion::Done);
        }
        let mut temp = tempfile::Builder::new();
        temp.prefix("luma-maven-");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            temp.permissions(fs::Permissions::from_mode(0o700));
        }
        let temp = temp
            .tempdir()
            .map_err(|_| anyhow!("Cannot create private Maven report directory"))?;
        let pom = temp.path().join("effective.xml");
        let profiles = temp.path().join("profiles.txt");
        let tree = temp.path().join("tree.json");
        let verbose = temp.path().join("verbose.txt");
        let result = async {
            if let Operation::Describe { plugin, base } = &self.operation {
                ensure!(plugin.split(':').all(identifier), "Invalid Maven plugin");
                let report = temp.path().join("plugin.txt");
                command
                    .args([
                        "-N",
                        "org.apache.maven.plugins:maven-help-plugin:3.5.1:describe",
                    ])
                    .arg(format!("-Dplugin={plugin}"))
                    .arg(format!("-Doutput={}", report.display()));
                run(
                    command,
                    output,
                    cancelled,
                    executor,
                    Duration::from_secs(300),
                )
                .await?;
                let goals = plugin_goals(plugin, &read_regular(&report, 4 * 1024 * 1024)?)?;
                let mut updated = (**base).clone();
                for entry in updated
                    .modules
                    .iter_mut()
                    .flat_map(|module| &mut module.plugins)
                {
                    if entry.coordinate == *plugin {
                        entry.goals.clone_from(&goals);
                    }
                }
                return Ok(Completion::Model(Arc::new(updated)));
            }
            command
                .args([
                    "org.apache.maven.plugins:maven-help-plugin:3.5.1:effective-pom",
                    "org.apache.maven.plugins:maven-dependency-plugin:3.8.1:tree",
                    "-Dverbose",
                    "-Dtokens=standard",
                    "-DoutputType=text",
                    "-DappendOutput=true",
                ])
                .arg(format!("-Doutput={}", pom.display()))
                .arg(format!("-DoutputFile={}", verbose.display()));
            run(
                command,
                output,
                cancelled,
                executor,
                Duration::from_secs(300),
            )
            .await?;
            let (mut command, _) = self.command(&environment, toolchains_path)?;
            // Both help goals write the same 'output' property. Separate their
            // executions and keep verbose conflict nodes out of the resolved tree.
            command
                .args([
                    "org.apache.maven.plugins:maven-help-plugin:3.5.1:all-profiles",
                    "org.apache.maven.plugins:maven-dependency-plugin:3.8.1:tree",
                    "-DoutputType=json",
                    "-DappendOutput=true",
                ])
                .arg(format!("-Doutput={}", profiles.display()))
                .arg(format!("-DoutputFile={}", tree.display()));
            run(
                command,
                output,
                cancelled,
                executor,
                Duration::from_secs(300),
            )
            .await?;
            let mut result = model::parse_reports(
                &read_regular(&pom, REPORT_LIMIT)?,
                &read_regular(&tree, REPORT_LIMIT / 2)?,
                &read_regular(&profiles, 4 * 1024 * 1024)?,
            )?;
            match read_regular(&verbose, REPORT_LIMIT / 2)
                .and_then(|report| super::graph::MavenDependencyGraph::parse(&result.modules,&report)) {
                Ok(graph) => result.graph = Some(Arc::new(graph)),
                Err(_) => output.send(Output::Line("[WARNING] Maven verbose dependency paths unavailable. See the resolved tree in Dependencies.".into())).await.map_err(|_| anyhow!("Maven console closed"))?,
            }
            if !self.offline {
                for (enabled, classifier) in [
                    (self.config.download_sources, "sources"),
                    (self.config.download_documentation, "javadoc"),
                    (self.config.download_annotations, "annotations"),
                ] {
                    if enabled != Some(true) { continue; }
                    let download = async {
                        let (mut command, _) = self.command(&environment, toolchains_path)?;
                        command.arg("org.apache.maven.plugins:maven-dependency-plugin:3.8.1:resolve")
                            .arg(format!("-Dclassifier={classifier}"));
                        run(command, output, cancelled, executor, Duration::from_secs(300)).await
                    };
                    if let Err(error) = download.await {
                        if cancelled.is_closed() { return Err(error); }
                        output.send(Output::Line(format!("[WARNING] Maven {classifier} download failed: {error}"))).await.map_err(|_| anyhow!("Maven console closed"))?;
                    }
                }
            }
            Ok(Completion::Model(Arc::new(result)))
        }
        .await;
        temp.close()
            .map_err(|_| anyhow!("Cannot clean up private Maven reports"))?;
        result
    }
}

fn plugin_goals(plugin: &str, report: &str) -> Result<Vec<String>> {
    let coordinate = report
        .lines()
        .next()
        .context("Empty Maven plugin description")?
        .trim();
    ensure!(
        coordinate == plugin
            || (plugin.split(':').count() == 2
                && coordinate
                    .strip_prefix(plugin)
                    .is_some_and(|tail| tail.starts_with(':'))),
        "Maven returned a different plugin"
    );
    let prefix = report
        .lines()
        .find_map(|line| line.strip_prefix("Goal Prefix: "))
        .filter(|prefix| identifier(prefix))
        .context("Missing plugin goal prefix")?;
    let goals: Vec<String> = report
        .lines()
        .filter_map(|line| {
            line.strip_prefix(prefix)?
                .strip_prefix(':')
                .filter(|goal| identifier(goal))
                .map(str::to_owned)
        })
        .collect();
    ensure!(
        !goals.is_empty() && goals.len() <= 4096,
        "No supported Maven goals in the plugin description"
    );
    Ok(goals)
}

async fn validate_tests(output: &Sender<Output>) -> Result<()> {
    let (validate, validated) = async_channel::bounded(1);
    output
        .send(Output::ValidateTests(validate))
        .await
        .map_err(|_| anyhow!("Maven console closed"))?;
    validated
        .recv()
        .await
        .map_err(|_| anyhow!("Maven operation cancelled"))?
}

async fn run(
    command: Command,
    output: &Sender<Output>,
    cancelled: &Receiver<()>,
    executor: &BackgroundExecutor,
    timeout: Duration,
) -> Result<()> {
    run_collecting(command, output, cancelled, executor, timeout, None, None).await
}

async fn run_collecting(
    command: Command,
    output: &Sender<Output>,
    cancelled: &Receiver<()>,
    executor: &BackgroundExecutor,
    timeout: Duration,
    collector: Option<&mut super::usage::Collector>,
    debug: Option<&TestRequest>,
) -> Result<()> {
    ensure!(!cancelled.is_closed(), "Maven operation cancelled");
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    ensure!(
        debug.is_none(),
        "Cannot verify test JVM ownership on this platform"
    );
    // Spawn errors may include a Debug dump of the command, including environment values.
    let mut child =
        Child::spawn(command, Stdio::null(), Stdio::piped(), Stdio::piped()).map_err(|_| {
            anyhow!("Cannot start Maven. Check the installation and Wrapper execute permission")
        })?;
    let stdout = child.stdout.take().context("Maven stdout unavailable")?;
    let stderr = child.stderr.take().context("Maven stderr unavailable")?;
    let result = {
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        let group = child.id();
        let listener = async {
            #[cfg(any(target_os = "macos", target_os = "linux"))]
            if let Some(request) = debug {
                let port = request.owned_debug_port(group, executor).await?;
                output
                    .send(Output::TestReady((group, port)))
                    .await
                    .map_err(|_| anyhow!("Maven console closed"))?;
            }
            futures::future::pending::<Result<std::process::ExitStatus>>().await
        }
        .fuse();
        let streams = async {
            futures::try_join!(pipe(stdout, output, collector), pipe(stderr, output, None))?;
            child
                .status()
                .await
                .map_err(|_| anyhow!("Cannot wait for Maven"))
        }
        .fuse();
        let cancel = cancelled.recv().fuse();
        let timeout = executor.timer(timeout).fuse();
        futures::pin_mut!(streams, cancel, timeout, listener);
        futures::select_biased! {
            _=cancel=>Err(anyhow!("Maven operation cancelled")),
            _=timeout=>Err(anyhow!("Maven operation timed out")),
            result=streams=>result,
            result=listener=>result,
        }
    };
    match result {
        Ok(status) if status.success() => Ok(()),
        Ok(status) => bail!("Maven failed ({status}). See Maven Console"),
        Err(error) => {
            // The launcher may already have exited while Maven or Surefire still
            // owns the pipes. Terminate the owned group before reaping its leader.
            child
                .kill()
                .map_err(|_| anyhow!("Could not terminate the Maven process group"))?;
            let wait = child.status().fuse();
            let timeout = executor.timer(Duration::from_secs(5)).fuse();
            futures::pin_mut!(wait, timeout);
            futures::select_biased! {
                status=wait=>{status.map_err(|_|anyhow!("Cannot confirm Maven termination"))?;}
                _=timeout=>bail!("Cannot confirm Maven termination"),
            }
            Err(error)
        }
    }
}

fn console_line(bytes: &[u8]) -> Option<Output> {
    static ANSI: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"\x1b\[[0-?]*[ -/]*[@-~]").expect("constant ANSI pattern"));
    static PRIVATE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)pass(word|phrase|wd)?\b|pwd\b|authorization|proxy-auth|\bbearer\b|\bbasic\s+[a-z\d+/=]{8}|secret|token|api[._-]?key|private[ _-]?key|credential|cookie|access[._-]?key|\bsessionid\b|\busername\b|[a-z][a-z\d+.-]*://|\b[\w.-]+@[^\s:]+:|\b[A-Z_][A-Z\d_]{2,}=|<[?/]?[A-Za-z]|-D\S+=").expect("constant redaction pattern")
    });
    let raw = String::from_utf8_lossy(bytes);
    let line = ANSI.replace_all(&raw, "");
    let line = line.trim();
    if line.is_empty() || line.chars().any(|ch| ch.is_control() && ch != '\t') {
        return None;
    }
    for (prefix, version) in [("Apache Maven ", true), ("Java version: ", false)] {
        if let Some(value) = line.strip_prefix(prefix) {
            let value = value.split([',', ' ']).next()?;
            return (identifier(value) && value.starts_with(|ch: char| ch.is_ascii_digit())).then(
                || {
                    if version {
                        Output::Version(value.to_owned())
                    } else {
                        Output::Java(value.to_owned())
                    }
                },
            );
        }
    }
    // Arbitrary plugin output and environment dumps can include entire secrets.
    // Keep Maven's diagnostics and progress, never raw properties, URIs or XML.
    if let Some(debug) = line.strip_prefix("[DEBUG] ") {
        for message in [
            "Reading global settings",
            "Reading user settings",
            "Reading global toolchains",
            "Reading user toolchains",
            "Using local repository",
            "Resolving plugin prefix",
            "Resolving artifact",
        ] {
            if debug.starts_with(message) {
                return Some(Output::Line(format!("[DEBUG] {message}")));
            }
        }
        return None;
    }
    let trusted_prefix = [
        "[INFO]",
        "[WARNING]",
        "[ERROR]",
        "[FATAL]",
        "[WARN]",
        "[WARN ]",
    ]
    .iter()
    .any(|prefix| line.starts_with(prefix));
    if !trusted_prefix {
        if line.contains("JAVA_HOME") {
            return Some(Output::Line(
                "Maven could not use JAVA_HOME. Check the configured JDK.".into(),
            ));
        }
        return None;
    }
    // Preserve fixed error categories even when Maven includes a repository URL
    // or XML snippet in its detailed explanation.
    if line.starts_with("[ERROR]")
        && ["401", "403", "407"].iter().any(|code| line.contains(code))
        && PRIVATE.is_match(line)
    {
        return Some(Output::Line(
            "[ERROR] Repository or proxy authentication failed".into(),
        ));
    }
    if line.starts_with("[ERROR]") || line.starts_with("[FATAL]") {
        let severity = if line.starts_with("[FATAL]") {
            "[FATAL]"
        } else {
            "[ERROR]"
        };
        for (pattern, category) in [
            (
                "Unknown lifecycle phase",
                "Unknown lifecycle phase. Check the Maven goal",
            ),
            ("Non-resolvable parent", "Cannot resolve the parent POM"),
            ("Non-resolvable import", "Cannot resolve an imported POM"),
            ("Non-parseable POM", "Cannot parse pom.xml"),
            ("Malformed POM", "Malformed pom.xml"),
            (
                "Could not resolve dependencies",
                "Cannot resolve project dependencies",
            ),
            (
                "Could not find artifact",
                "Artifact not found in configured repositories",
            ),
            (
                "No plugin found",
                "Plugin not found in configured repositories",
            ),
            ("COMPILATION ERROR", "Compilation failed"),
            ("There are test failures", "Test failures reported by Maven"),
            (
                "Could not find the selected project",
                "Module is not in the active reactor",
            ),
            ("Failed to execute goal", "Maven goal failed"),
            ("Could not find toolchain", "No matching Maven toolchain"),
            (
                "invalid target release",
                "Compiler does not support the target release",
            ),
            ("settings.xml", "Check Maven settings.xml"),
        ] {
            if line.contains(pattern) {
                return Some(Output::Line(format!("{severity} {category}")));
            }
        }
    }
    if line.starts_with("[FATAL]") {
        return Some(Output::Line("[FATAL] Maven reported a fatal error".into()));
    }
    if PRIVATE.is_match(line) {
        let description = if line.contains("401") || line.contains("403") || line.contains("407") {
            "[ERROR] Repository or proxy authentication failed"
        } else if line.contains("offline") {
            "[ERROR] Artifact unavailable in offline mode"
        } else if line.starts_with("[ERROR]") || line.starts_with("[FATAL]") {
            "[ERROR] Maven diagnostic contains private data and was hidden"
        } else {
            return None;
        };
        return Some(Output::Line(description.into()));
    }
    static BUILD: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^\[(?:INFO|WARNING|WARN|ERROR)\]\s+(?:BUILD (?:SUCCESS|FAILURE)|-+|(?:--- |Building |Running |Compiling |Recompiling |Copying |Using |Installing |Packaging |Skipping |Reactor (?:Build Order|Summary)|Results:|Total time:|Finished at:|Scanning for projects|Nothing to compile|No sources to compile|No tests to run|Tests (?:are skipped|run: \d+)|[\w. -]+\.{3,} (?:SUCCESS|SKIPPED|FAILURE)|[\w./\\ :\-]+\.java:\[\d+,\d+\]).*)$").expect("constant Maven output pattern")
    });
    if BUILD.is_match(line) {
        return Some(Output::Line(line.to_owned()));
    }
    None
}

async fn pipe(
    mut reader: impl AsyncRead + Unpin,
    output: &Sender<Output>,
    mut collector: Option<&mut super::usage::Collector>,
) -> Result<()> {
    const MAX_LINE: usize = 8192;
    let mut chunk = [0; 4096];
    let mut line = Vec::new();
    let mut overflow = false;
    loop {
        let count = reader
            .read(&mut chunk)
            .await
            .map_err(|_| anyhow!("Maven console stream failed"))?;
        for byte in chunk
            .iter()
            .take(count)
            .copied()
            .chain((count == 0).then_some(b'\n'))
        {
            if byte == b'\n' || byte == b'\r' {
                if !overflow && let Some(collector) = &mut collector {
                    collector.line(&line);
                }
                if !overflow && let Some(message) = console_line(&line) {
                    output
                        .send(message)
                        .await
                        .map_err(|_| anyhow!("Maven console closed"))?;
                }
                line.clear();
                overflow = false;
            } else if line.len() < MAX_LINE {
                line.push(byte)
            } else {
                overflow = true;
            }
        }
        if count == 0 {
            return Ok(());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::AppContext as _;

    #[test]
    fn offline_wrapper_requires_an_exact_cached_distribution() -> Result<()> {
        let temporary = tempfile::tempdir()?;
        let root = temporary.path().canonicalize()?;
        let properties = root.join("maven-wrapper.properties");
        let base = root.join("cache");
        let mut environment = HashMap::default();
        environment.insert("MAVEN_USER_HOME".into(), base.display().to_string());
        let distribution = "https://example.invalid/apache-maven-3.9.12-bin.zip";
        fs::write(&properties, format!("distributionUrl={distribution}"))?;
        assert!(offline_distribution(&properties, &root, &environment).is_err());
        let cached = base.join("wrapper/dists/apache-maven-3.9.12/example");
        fs::create_dir_all(cached.join("bin"))?;
        let launcher = cached.join("bin").join(MVN);
        fs::write(&launcher, [])?;
        fs::write(
            cached.join("mvnw.url"),
            "https://different.invalid/apache-maven-3.9.12-bin.zip",
        )?;
        assert!(offline_distribution(&properties, &root, &environment).is_err());
        fs::write(cached.join("mvnw.url"), distribution)?;
        assert_eq!(
            offline_distribution(&properties, &root, &environment)?,
            Some(launcher)
        );
        fs::write(
            &properties,
            format!("distributionUrl=file:///local.zip\ndistributionUrl={distribution}"),
        )?;
        assert!(offline_distribution(&properties, &root, &environment).is_err());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn trusted_worktree_does_not_follow_an_external_wrapper_or_report() -> Result<()> {
        let temporary = tempfile::tempdir()?;
        let root = temporary.path().canonicalize()?;
        let directory = root.join("workspace");
        fs::create_dir(&directory)?;
        let outside = root.join("external");
        fs::write(&outside, "unused")?;
        let link = directory.join(WRAPPER);
        std::os::unix::fs::symlink(&outside, &link)?;
        assert!(local_file(&link, &directory).is_err());
        assert!(read_regular(&link, 64).is_err());
        Ok(())
    }
    #[test]
    fn plugin_descriptions_require_matching_coordinates_and_exact_prefix() {
        let report = "x:example:1\nGoal Prefix: example\n\nexample:first\n  Description: other:skip\nexample:second\nother:ignore\n";
        assert_eq!(
            plugin_goals("x:example:1", report).expect("description"),
            ["first", "second"]
        );
        assert!(plugin_goals("x:wrong:1", report).is_err());
        assert!(
            plugin_goals(
                "x:example:1",
                "x:example:1\nGoal Prefix: example\nexample:-f"
            )
            .is_err()
        );
        assert!(
            matches!(console_line(b"[ERROR] Unknown lifecycle phase (use <plugin>:<goal>)"),Some(Output::Line(message)) if message.contains("Unknown lifecycle phase"))
        );
    }

    #[test]
    fn maven_output_levels_keep_debug_values_private() -> Result<()> {
        let Some(Output::Line(debug)) =
            console_line(b"[DEBUG] Reading user settings from /private/path")
        else {
            bail!("missing settings event");
        };
        assert_eq!(debug, "[DEBUG] Reading user settings");
        assert!(visible(MavenOutput::Debug, &debug));
        assert!(!visible(MavenOutput::Info, &debug));
        assert!(console_line(b"[DEBUG] user properties: hidden").is_none());
        assert!(visible(MavenOutput::Warn, "[WARNING] test"));
        assert!(!visible(MavenOutput::Error, "[WARNING] test"));
        assert!(visible(MavenOutput::Fatal, "[FATAL] test"));
        assert!(!visible(MavenOutput::Disabled, "[FATAL] test"));
        Ok(())
    }

    #[test]
    fn console_output_cannot_announce_a_debug_listener() -> Result<()> {
        let lines = b"[INFO] Listening for transport dt_socket at address: 54657\nListening for transport dt_socket at address: 5005\n";
        let (sender, messages) = async_channel::bounded(4);
        smol::block_on(pipe(futures::io::Cursor::new(lines), &sender, None))?;
        assert!(messages.is_empty());
        Ok(())
    }

    #[test]
    fn console_filters_unstructured_output_and_segmented_values() {
        let mut input = vec![b'x'; 9100];
        input.extend_from_slice(b"\n[INFO] BUILD SUCCESS\r\n[INFO] unknown-private-field\n[INFO] arbitrary-marker\n[ERROR] arbitrary-marker\n[INFO] Tests run: 2, Failures: 0, Errors: 0, Skipped: 0\n");
        let (tx, rx) = async_channel::bounded(12);
        smol::block_on(pipe(futures::io::Cursor::new(input), &tx, None)).expect("stream output");
        drop(tx);
        let mut text = String::new();
        while let Ok(Output::Line(line)) = rx.try_recv() {
            text.push_str(&line)
        }
        assert!(text.contains("BUILD SUCCESS") && text.contains("Tests run: 2"));
        assert!(!text.contains("marker") && !text.contains("unknown-private-field"));
        assert!(!text.contains("xxxx"));
    }

    #[cfg(unix)]
    #[gpui::test]
    async fn cancel_reaps_wrapper_descendants_after_launcher_exits(cx: &mut gpui::TestAppContext) {
        cx.executor().allow_parking();
        let directory = tempfile::tempdir().expect("child directory");
        let mut command = util::command::new_std_command("/bin/sh");
        command.current_dir(directory.path()).args([
            "-c",
            "(sleep 1; touch orphan) & echo '[INFO] BUILD SUCCESS'; exit 0",
        ]);
        let (cancel, cancelled) = async_channel::bounded(1);
        let (tx, rx) = async_channel::bounded(3);
        let executor = cx.executor();
        let operation = cx.background_spawn(async move {
            run(command, &tx, &cancelled, &executor, Duration::from_secs(10)).await
        });
        rx.recv().await.expect("launcher started");
        smol::unblock(|| std::thread::sleep(Duration::from_millis(100))).await;
        cancel.close();
        assert!(operation.await.is_err());
        smol::unblock(|| std::thread::sleep(Duration::from_millis(1100))).await;
        assert!(!directory.path().join("orphan").exists());
    }
}

#[cfg(test)]
mod java_runtime_tests {
    use super::*;
    use crate::java_runtime::tests::jdk;

    fn request(directory: &Path) -> Request {
        Request {
            worktree: directory.into(),
            directory: directory.to_path_buf(),
            java: Default::default(),
            excluded_roots: vec![directory.to_path_buf()],
            config: MavenSettingsContent::default(),
            offline: true,
            profiles: Default::default(),
            operation: Operation::Import,
        }
    }

    #[test]
    fn maven_goal_options_are_scoped_and_offline_wins() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let base = tmp.path().canonicalize()?;
        let root = base.join("project");
        let home = base.join("maven");
        fs::create_dir_all(home.join("bin"))?;
        fs::create_dir_all(root.join(".mvn"))?;
        fs::create_dir_all(home.join("lib"))?;
        fs::write(home.join("lib/maven-core-3.9.12.jar"), [])?;
        fs::write(home.join("bin").join(MVN), [])?;
        fs::write(root.join("pom.xml"), "<project/>")?;
        fs::write(root.join(".mvn/maven.config"), "-X")?;
        let mut request = request(&root);
        request.config = MavenSettingsContent {
            home: Some(home.display().to_string()),
            recursive: Some(false),
            print_errors: Some(true),
            update_snapshots: Some(true),
            checksum_policy: Some(MavenChecksums::Strict),
            failure_mode: Some(MavenFailure::FailAtEnd),
            threads: Some("1.5C".into()),
            use_maven_config: Some(false),
            ..Default::default()
        };
        let args = |request: &Request| -> Result<Vec<String>> {
            let (command, _) = request.command(&HashMap::default(), None)?;
            assert!(
                command
                    .get_envs()
                    .any(|(key, value)| key == "MAVEN_BASEDIR" && value == Some(home.as_os_str()))
            );
            Ok(command
                .get_args()
                .map(|arg| arg.to_string_lossy().into_owned())
                .collect())
        };
        let import = args(&request)?;
        assert!(
            ["-o", "-e", "-C"]
                .iter()
                .all(|arg| import.iter().any(|value| value == arg))
        );
        assert!(
            !import
                .iter()
                .any(|value| matches!(value.as_str(), "-N" | "-U" | "-fae" | "-T1.5C"))
        );
        request.operation = Operation::Run {
            module: None,
            goals: vec!["validate".into()],
        };
        request.offline = false;
        let run = args(&request)?;
        assert!(
            ["-N", "-U", "-fae", "-T1.5C"]
                .iter()
                .all(|arg| run.iter().any(|value| value == arg))
        );
        request.config.threads = Some("4 -e".into());
        assert!(request.command(&HashMap::default(), None).is_err());
        request.config.threads = None;
        fs::write(root.join(".mvn/jvm.config"), "-Xmx256m")?;
        assert!(request.command(&HashMap::default(), None).is_err());
        request.config.use_maven_config = Some(true);
        fs::write(root.join(".mvn/maven.config"), "--offline\n")?;
        request.apply_project_offline();
        let (command, _) = request.command(&HashMap::default(), None)?;
        assert!(command.get_args().any(|arg| arg == "-o"));
        assert!(!command.get_args().any(|arg| arg == "-U"));
        assert!(
            command
                .get_envs()
                .any(|(key, value)| key == "MAVEN_BASEDIR" && value == Some(root.as_os_str()))
        );
        request.config.home = Some(base.join("missing").display().to_string());
        assert!(request.command(&HashMap::default(), None).is_err());
        Ok(())
    }

    #[test]
    fn java_runtime_maven_toolchain_is_ephemeral_and_escaped() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path().join("worktree");
        let home = jdk(&tmp.path().join("tools & sdk"), "21.0.1")?;
        let mut request = request(&root);
        request
            .java
            .assign(&root, None, "maven_toolchain", None, Some(&home))?;
        #[cfg(not(windows))]
        {
            let file = request.toolchains()?.context("generated toolchains")?;
            let name = file.path().to_owned();
            let text = fs::read_to_string(&name)?;
            assert!(text.contains("tools &amp; sdk") && text.contains("<version>21</version>"));
            drop(file);
            assert!(!name.exists());
        }
        #[cfg(windows)]
        assert!(request.toolchains().is_err());
        request.java.assign(
            &root,
            None,
            "maven_importer",
            None,
            Some(&tmp.path().join("missing")),
        )?;
        assert!(
            request
                .selected_jdk(JdkRole::MavenImporter, home.to_str())
                .is_err()
        );
        let other = jdk(&tmp.path().join("other-project/sdk"), "21")?;
        request
            .excluded_roots
            .push(tmp.path().join("other-project"));
        request
            .java
            .assign(&root, None, "maven_runner", None, Some(&other))?;
        assert!(request.selected_jdk(JdkRole::MavenRunner, None).is_err());
        Ok(())
    }

    #[test]
    #[ignore = "requires an isolated offline Maven installation, JDK 17/21/25 and a Java fixture"]
    fn java_runtime_maven_compiler_and_toolchain() -> Result<()> {
        let required = |name: &str| {
            env::var_os(name)
                .map(PathBuf::from)
                .with_context(|| format!("Missing {name}"))
        };
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let source = root.join("src/main/java/org/apache/commons/collections4");
        fs::create_dir_all(&source)?;
        fs::copy(required("LUMA_JDK_SAMPLE")?, source.join("Factory.java"))?;
        let fixture = required("LUMA_MAVEN_FIXTURE")?;
        let mut request = request(&root);
        request.config.home = Some(required("LUMA_MAVEN_HOME")?.display().to_string());
        request.config.local_repository = Some(fixture.join("repository").display().to_string());
        request.config.settings = Some(fixture.join("settings.xml").display().to_string());
        request.config.global_settings = Some(fixture.join("global.xml").display().to_string());
        request.config.runner_java_home = Some(required("LUMA_JDK_21")?.display().to_string());
        request.config.importer_java_home = Some(required("LUMA_JDK_17")?.display().to_string());
        request.java.assign(
            &root,
            None,
            "maven_importer",
            None,
            Some(&required("LUMA_JDK_25")?),
        )?;
        request.java.assign(
            &root,
            None,
            "maven_runner",
            None,
            Some(&required("LUMA_JDK_17")?),
        )?;
        for mode in ["compiler", "maven_toolchain"] {
            let toolchain = if mode == "maven_toolchain" {
                "<jdkToolchain><version>21</version></jdkToolchain>"
            } else {
                ""
            };
            let pom = format!(
                r#"<project><modelVersion>4.0.0</modelVersion><groupId>local</groupId>
                <artifactId>jdk-check</artifactId><version>1</version>
                <build><plugins><plugin><artifactId>maven-compiler-plugin</artifactId><version>3.10.1</version>
                <configuration><release>21</release>{toolchain}</configuration>
                </plugin></plugins></build></project>"#
            );
            fs::write(root.join("pom.xml"), pom)?;
            request.java.assign(&root, None, "compiler", None, None)?;
            request
                .java
                .assign(&root, None, mode, None, Some(&required("LUMA_JDK_21")?))?;
            let file = request.toolchains()?;
            let toolchains = file.as_ref().map(|file| file.path());
            request.operation = Operation::Import;
            let (import, _) = request.command(&HashMap::default(), toolchains)?;
            let report = smol::block_on(
                smol::process::Command::from(import)
                    .arg("validate")
                    .output(),
            )?;
            ensure!(
                report.status.success()
                    && String::from_utf8_lossy(&report.stdout).contains("Java version: 25."),
                "Expected Maven importer JDK 25"
            );
            request.operation = Operation::Run {
                module: None,
                goals: vec!["compile".into()],
            };
            let (compile, _) = request.command(&HashMap::default(), toolchains)?;
            let output = smol::block_on(
                smol::process::Command::from(compile)
                    .arg("org.apache.maven.plugins:maven-compiler-plugin:3.10.1:compile")
                    .output(),
            )?;
            for line in output.stdout.split(|b| *b == b'\n') {
                if let Some(Output::Line(line)) = console_line(line) {
                    println!("{line}");
                }
            }
            ensure!(
                output.status.success()
                    && String::from_utf8_lossy(&output.stdout).contains("Java version: 17."),
                "Expected Maven runner JDK 17 and successful compilation ({mode})"
            );
            let class = root.join("target/classes/org/apache/commons/collections4/Factory.class");
            ensure!(
                fs::read(&class)?.get(6..8) == Some([0u8, 65].as_slice()),
                "Expected Java 21 bytecode"
            );
            fs::remove_file(class)?;
            println!("Importer 25, runner 17, {mode} 21 compiled Java 21 bytecode");
        }
        Ok(())
    }
}
