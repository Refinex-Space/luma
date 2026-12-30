pub(crate) mod junit;

use super::{
    MavenModel, MavenModule, MavenProject, MavenStore, Operation,
    archive::{self, Directory},
    runner::{self, Request},
};
use crate::{
    Project,
    java_context::TestRelation,
    java_project::{JavaProjectKind, JavaProjectSnapshot},
    java_runtime::{JdkRole, check_compatibility, inspect_jdk, resolve_jdk},
};
use anyhow::{Context as _, Result, anyhow, bail, ensure};
use async_channel::{Receiver, Sender};
use gpui::{App, AsyncApp, Context, Subscription, Task, WeakEntity};
use lsp::LanguageServerId;
use quick_xml::{Reader, XmlVersion, events::Event};
#[cfg(test)]
use std::env;
use std::{
    collections::BTreeSet,
    io::Read as _,
    path::{Component, Path, PathBuf},
    process::Command,
    sync::Arc,
};

pub(crate) struct TestRequest {
    pub module: PathBuf,
    pub selectors: Vec<String>,
    pub integration: bool,
    pub java: PathBuf,
    pub debug_port: Option<u16>,
    pub platform: Option<junit::Platform>,
}

pub(crate) struct TestRun {
    pub id: u64,
    pub ready: Receiver<(u32, u16)>,
    pub result: Receiver<Result<TestReport>>,
}

#[derive(Clone, Debug)]
pub struct TestReport {
    pub success: bool,
    pub cases: Vec<TestCase>,
    pub error: Option<String>,
    outcome: TestOutcome,
    pub(crate) retry: Option<junit::Retry>,
    pub(crate) complete: bool,
    invocation_run: bool,
}

/// A process exit alone cannot establish that a selected test executed. XML
/// reports and the agent's bounded console summaries use the same precedence.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TestOutcome {
    NoTarget,
    Cancelled,
    Truncated,
    MissingReport,
    AllSkipped,
    Failed,
    Passed,
}

impl TestOutcome {
    pub fn label(self) -> &'static str {
        match self {
            Self::Passed => i18n::t("Passed"),
            Self::Failed => i18n::t("Failed"),
            Self::Cancelled => i18n::t("Cancelled"),
            Self::NoTarget => i18n::t("No tests ran"),
            Self::AllSkipped => i18n::t("All tests skipped"),
            Self::MissingReport => i18n::t("Incomplete test report"),
            Self::Truncated => i18n::t("Test report truncated"),
        }
    }

    pub fn merge(self, other: Self) -> Self {
        use TestOutcome::*;
        match (self, other) {
            (Failed, _) | (_, Failed) => Failed,
            (Cancelled, _) | (_, Cancelled) => Cancelled,
            (Truncated, _) | (_, Truncated) => Truncated,
            (MissingReport, _) | (_, MissingReport) => MissingReport,
            (NoTarget, _) | (_, NoTarget) => NoTarget,
            (Passed, _) | (_, Passed) => Passed,
            (AllSkipped, AllSkipped) => AllSkipped,
        }
    }
}

impl TestReport {
    pub fn is_invocation_run(&self) -> bool {
        self.invocation_run
    }

    pub fn failed_invocation_count(&self) -> Option<usize> {
        self.retry.as_ref().map(junit::Retry::len)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn failed_for_test(reason: &str) -> Self {
        Self {
            success: false,
            cases: Vec::new(),
            error: Some(reason.into()),
            outcome: TestOutcome::Failed,
            complete: false,
            retry: None,
            invocation_run: false,
        }
    }

    pub fn completed_outcome(&self) -> Option<TestOutcome> {
        let outcome = self.outcome();
        // A Maven or debugger failure with only passing XML is not a test failure.
        (self.complete
            && (outcome != TestOutcome::Failed
                || self
                    .cases
                    .iter()
                    .any(|case| matches!(case.status, TestStatus::Failed | TestStatus::Error))))
        .then_some(outcome)
    }

    pub fn outcome(&self) -> TestOutcome {
        // MavenStore can still reject an otherwise valid report if a debug
        // invocation failed to start its suspended JVM.
        if self.outcome == TestOutcome::Passed && !self.success {
            TestOutcome::Failed
        } else {
            self.outcome
        }
    }

    pub(crate) fn cancelled() -> Self {
        Self {
            outcome: TestOutcome::Cancelled,
            complete: false,
            retry: None,
            invocation_run: false,
            success: false,
            cases: Vec::new(),
            error: None,
        }
    }
}

#[derive(Clone, Debug)]
pub struct TestCase {
    pub class: String,
    pub name: String,
    pub status: TestStatus,
    pub duration_ms: u64,
    pub message: Option<String>,
    pub line: Option<u32>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TestStatus {
    Passed,
    Failed,
    Error,
    Skipped,
}

pub(super) struct TestSession {
    module: PathBuf,
    pub(super) relation: Option<TestRelation>,
    model: Arc<MavenModel>,
    pub(super) server: LanguageServerId,
    revision: u64,
    pub(super) awaiting_debug: bool,
    precise: bool,
    ready: Sender<(u32, u16)>,
    result: Sender<Result<TestReport>>,
    _watch_import: Subscription,
    _watch_owner: Task<()>,
}

pub(crate) fn validate_related_launch(
    project: WeakEntity<Project>,
    relation: TestRelation,
    permit: Sender<Result<()>>,
    job_current: impl FnOnce(&mut AsyncApp) -> bool + 'static,
    cx: &mut App,
) {
    // Reconstructing the impact scope reads the Maven model. Do it outside
    // the MavenStore update, after the worker has prepared the real command.
    cx.spawn(async move |cx| {
        let result = async {
            let current = |cx: &AsyncApp| {
                project.read_with(cx, |project, cx| {
                    ensure!(
                        relation.is_current(project, cx),
                        "The related test has changed. Analyze the method again"
                    );
                    anyhow::Ok(project.fs().clone())
                })?
            };
            let fs = current(cx)?;
            relation.verify_checkout(fs.as_ref()).await?;
            current(cx)?;
            ensure!(job_current(cx), "Maven operation cancelled");
            anyhow::Ok(())
        }
        .await;
        if permit.try_send(result).is_err() {
            log::debug!("Maven test worker closed before receiving the launch decision");
        }
    })
    .detach();
}

impl TestSession {
    pub(super) fn ready(&mut self, port: (u32, u16)) -> bool {
        let sent = self.awaiting_debug && self.ready.try_send(port).is_ok();
        self.awaiting_debug = false;
        self.ready.close();
        sent
    }

    pub(super) fn finish(self, result: Result<TestReport>) {
        let result = match result {
            Err(error) if error.to_string() == "Maven operation cancelled" => {
                Ok(TestReport::cancelled())
            }
            result => result,
        };
        if self.result.try_send(result).is_err() {
            log::debug!("Java test result receiver closed");
        }
    }
}

impl MavenStore {
    fn test_reactor(
        &self,
        module: &Path,
    ) -> Result<(&MavenProject, &Arc<MavenModel>, &MavenModule)> {
        let member = self.get(module).context("Unknown Maven module")?;
        let mut matches = self.roots().filter_map(|root| {
            if root.worktree != member.worktree
                || root.stale
                || !module.starts_with(&root.directory)
                || self
                    .resumed_roots
                    .as_ref()
                    .is_some_and(|resumed| !resumed.contains(&root.directory))
            {
                return None;
            }
            let model = root.model.as_ref()?;
            let mut modules = model
                .modules
                .iter()
                .filter(|entry| entry.directory() == Some(module));
            let entry = modules.next()?;
            (modules.next().is_none()).then_some((root, model, entry))
        });
        let (reactor, model, entry) = matches
            .next()
            .context("Sync the Maven reactor before running tests")?;
        ensure!(
            matches.next().is_none()
                && model
                    .modules
                    .iter()
                    .filter(|other| {
                        other.group_id == entry.group_id && other.artifact_id == entry.artifact_id
                    })
                    .count()
                    == 1,
            "Ambiguous Maven test module"
        );
        Ok((reactor, model, entry))
    }

    fn test_import(
        &self,
        reactor: &MavenProject,
        cx: &App,
    ) -> Option<(LanguageServerId, Arc<JavaProjectSnapshot>)> {
        let snapshot = self.java_snapshot(reactor, cx)?;
        let project = self.project.upgrade()?;
        let (id, _) = project
            .read(cx)
            .java_projects_for_worktree(reactor.worktree)
            .next()?;
        Some((id, snapshot))
    }

    /// The caller checks the selected tests against JDT discovery for the entire
    /// reactor. Maven applies the selector to every prerequisite selected by -am.
    pub(crate) fn run_java_tests(
        &mut self,
        mut request: TestRequest,
        relation: Option<TestRelation>,
        cx: &mut Context<Self>,
    ) -> Result<TestRun> {
        ensure!(
            self.enabled && !self.closed,
            "Maven requires a local, private worktree"
        );
        ensure!(self.job.is_none(), "Maven is already running");
        request.validate()?;
        let module = request.module.clone();
        let (reactor, model, entry) = self.test_reactor(&module)?;
        let directory = reactor.directory.clone();
        let precise = request.retry().is_some();
        if let Some(platform) = request.platform.as_mut() {
            platform.repository = reactor.repository.clone();
        }
        let (server, snapshot) = self
            .test_import(reactor, cx)
            .context("Wait for Java project import")?;
        ensure!(
            snapshot
                .module(&module)
                .is_some_and(|entry| entry.kind == JavaProjectKind::Maven),
            "The selected module is not a current JDT Maven project"
        );
        let coordinate = format!("{}:{}", entry.group_id, entry.artifact_id);
        let model = model.clone();
        let project = self.project.upgrade().context("Project closed")?;
        let tree = self
            .authorized_tree(&directory, cx)
            .context("Maven tests require a trusted worktree")?;
        ensure!(
            snapshot.root == tree.read(cx).abs_path(),
            "Java project worktree changed"
        );
        let awaiting_debug = request.debug_port.is_some();
        self.start(
            &directory,
            Operation::Tests {
                module: coordinate,
                request,
            },
            cx,
        );
        let id = self
            .job
            .as_ref()
            .context("Could not start Maven tests")?
            .generation;
        let (ready, started) = async_channel::bounded(1);
        let (result, completed) = async_channel::bounded(1);
        let watch_import = cx.observe(&project, |this, _, cx| {
            if this.testing.is_some() && !this.current_test(cx) {
                this.abort();
                cx.notify();
            }
        });
        // A dropped owner must not leave a suspended fork behind. The generation
        // check also protects a subsequent run from an old receiver's close event.
        let watch_owner = cx.spawn({
            let result = result.clone();
            async move |this, cx| {
                result.closed().await;
                if let Some(store) = this.upgrade() {
                    store.update(cx, |store, cx| store.cancel_java_tests(id, cx));
                }
            }
        });
        self.testing = Some(TestSession {
            module,
            relation,
            model,
            server,
            revision: snapshot.revision,
            awaiting_debug,
            precise,
            ready,
            result,
            _watch_import: watch_import,
            _watch_owner: watch_owner,
        });
        Ok(TestRun {
            id,
            ready: started,
            result: completed,
        })
    }

    pub(crate) fn cancel_java_tests(&mut self, id: u64, cx: &mut Context<Self>) {
        if self.testing.is_some() && self.job.as_ref().is_some_and(|job| job.generation == id) {
            self.cancel(cx);
        }
    }

    pub(super) fn current_test(&self, cx: &App) -> bool {
        let (Some(test), Some(job)) = (&self.testing, &self.job) else {
            return false;
        };
        self.enabled
            && !self.closed
            && !test.result.is_closed()
            && (!test.precise
                || self.project.upgrade().is_some_and(|project| {
                    project
                        .read(cx)
                        .java_test_inputs_current(job.generation, job.worktree, cx)
                }))
            && self
                .get(&test.module)
                .is_some_and(|module| module.worktree == job.worktree)
            && self.get(&job.directory).is_some_and(|root| {
                root.worktree == job.worktree
                    && !root.stale
                    && root
                        .model
                        .as_ref()
                        .is_some_and(|model| Arc::ptr_eq(model, &test.model))
                    // Source attachment lookups may clone an existing snapshot
                    // without changing its import revision.
                    && self.test_import(root, cx).is_some_and(|(id, snapshot)| {
                        id == test.server && snapshot.revision == test.revision
                    })
            })
    }
}

fn identifier(name: &str) -> bool {
    let mut characters = name.chars();
    characters
        .next()
        .is_some_and(|ch| ch.is_alphabetic() || matches!(ch, '_' | '$'))
        && characters.all(|ch| ch.is_alphanumeric() || matches!(ch, '_' | '$'))
}

impl TestCase {
    pub(crate) fn method(&self) -> Option<&str> {
        reported_method(&self.name)
    }
}

// Surefire 2.x escapes parentheses as braces when a report suffix is used.
// Keep the complete reporting name for display and invocation matching. Only
// a well-formed suffix can contribute a method-level selection.
fn reported_method(name: &str) -> Option<&str> {
    reported_signature(name).map(|(method, _)| method)
}

fn reported_signature(name: &str) -> Option<(&str, Option<&str>)> {
    let (method, mut suffix) = name.split_at(name.find(['(', '{', '[']).unwrap_or(name.len()));
    if !identifier(method) {
        return None;
    }
    let mut signature = None;
    if let Some(close) = match suffix.as_bytes().first() {
        Some(b'(') => Some(')'),
        Some(b'{') => Some('}'),
        _ => None,
    } {
        let (types, rest) = suffix.get(1..)?.split_once(close)?;
        if !types.is_empty()
            && !types.split(',').all(|kind| {
                let base = kind.trim().trim_end_matches("[]");
                base.split('.').all(identifier)
            })
        {
            return None;
        }
        signature = Some(types);
        suffix = rest;
    }
    if !suffix.is_empty() {
        let display = suffix.strip_prefix('[')?.strip_suffix(']')?;
        if display.is_empty() || display.chars().any(char::is_control) {
            return None;
        }
        let mut depth = 0usize;
        for character in display.chars() {
            match character {
                '[' => depth += 1,
                ']' => depth = depth.checked_sub(1)?,
                _ => {}
            }
        }
        if depth != 0 {
            return None;
        }
    }
    Some((method, signature))
}

fn selector_parts(value: &str) -> (&str, Option<&str>) {
    value
        .split_once('#')
        .map_or((value, None), |(class, method)| (class, Some(method)))
}

impl TestRequest {
    pub(super) fn retry(&self) -> Option<&junit::Retry> {
        self.platform.as_ref()?.retry.as_ref()
    }

    fn validate(&self) -> Result<()> {
        ensure!(
            self.platform.is_none() || (!self.integration && self.debug_port.is_none()),
            "Invalid JUnit selection for this runner"
        );
        ensure!(
            self.debug_port.is_none() || cfg!(any(target_os = "macos", target_os = "linux")),
            "Maven test debugging requires JVM ownership checks available on macOS and Linux"
        );
        ensure!(
            self.module.is_absolute()
                && self.java.is_absolute()
                && !self
                    .module
                    .components()
                    .chain(self.java.components())
                    .any(|part| part == Component::ParentDir),
            "Invalid Maven test path"
        );
        ensure!(
            !self.selectors.is_empty() && self.selectors.len() <= 4096,
            "Select 1 to 4096 Java tests"
        );
        let mut bytes = 0;
        for selector in &self.selectors {
            let (class, method) = selector_parts(selector);
            ensure!(
                selector.len() <= 1024
                    && class.split('.').all(identifier)
                    && method.is_none_or(identifier),
                "Expected a Java class or class#method"
            );
            bytes += selector.len() + 1;
        }
        ensure!(
            bytes <= if cfg!(windows) { 6144 } else { 96 * 1024 },
            "Too many test selectors for one Maven invocation"
        );
        Ok(())
    }

    pub(super) fn goals(&self) -> &'static [&'static str] {
        if self.retry().is_some() {
            &["test-compile"]
        } else if self.integration {
            &[
                "test-compile",
                "failsafe:integration-test",
                "failsafe:verify",
            ]
        } else {
            &["test-compile", "surefire:test"]
        }
    }

    pub(super) fn prepare(
        &self,
        command: &mut Command,
        module: &str,
        maven: &Request,
    ) -> Result<Reports<'_>> {
        self.validate()?;
        ensure!(
            module.split(':').count() == 2 && module.split(':').all(runner::identifier),
            "Invalid Maven module selector"
        );
        let home = self.java.ancestors().nth(2).context("Missing test JDK")?;
        let jdk = inspect_jdk(home, &maven.excluded_roots)?;
        let selection = resolve_jdk(
            &maven.java,
            &maven.worktree,
            Some(&self.module),
            JdkRole::Run,
            None,
        );
        check_compatibility(&jdk, JdkRole::Run, selection.language_level)?;
        let java = jdk.java_executable();
        ensure!(self.java == java, "Invalid Java test executable");
        runner::configured_path(java.to_str().context("Invalid Java test executable")?)?;

        let directory = archive::module_directory(&maven.directory, &self.module)?;
        ensure!(
            directory.regular_file("pom.xml")?.is_some(),
            "Missing test module POM"
        );
        let reports = Reports {
            directory,
            suffix: format!("luma{:032x}", rand::random::<u128>()),
            request: self,
        };
        // Refuse existing linked output directories before Maven can write to them.
        reports.output_directory()?;
        if self.retry().is_some() {
            command
                .args(["-T1", "-pl", module, "-am"])
                .args(self.goals());
            return Ok(reports);
        }
        let (plugin, property) = if self.integration {
            ("failsafe", "it.test")
        } else {
            ("surefire", "test")
        };
        command
            .args(["-T1", "-pl", module, "-am"])
            .args(self.goals())
            .arg(format!("-D{property}={}", self.selectors.join(",")))
            .arg(format!("-D{plugin}.failIfNoSpecifiedTests=false"))
            // Failsafe also uses the surefire property for this shared parameter.
            .arg(format!("-Dsurefire.reportNameSuffix={}", reports.suffix))
            .arg(format!("-Djvm={}", java.display()))
            .args([
                "-DforkCount=1",
                "-DreuseForks=true",
                "-DenablePropertiesElement=false",
                "-DenableOutErrElements=false",
            ]);
        if let Some(port) = self.debug_port {
            command.arg(format!("-Dmaven.{plugin}.debug={}", jdwp_option(port)));
        } else if let Some(count) = maven.config.test_reruns {
            ensure!(count <= 10, "Maven test reruns must be between 0 and 10");
            command.arg(format!("-D{plugin}.rerunFailingTestsCount={count}"));
        }
        if let Some(trim) = maven.config.trim_test_stack_trace {
            command.arg(format!("-DtrimStackTrace={trim}"));
        }
        Ok(reports)
    }
}

pub(crate) async fn recheck_test_listener(
    group: u32,
    port: u16,
    java: PathBuf,
    module: PathBuf,
) -> Result<()> {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        let ports = owned_listeners(
            group,
            &java.canonicalize()?,
            &module.canonicalize()?,
            &jdwp_option(0),
        )
        .await?;
        ensure!(
            ports == [port],
            "Java test process changed before the debugger attached"
        );
        Ok(())
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        drop((group, port, java, module));
        bail!("Cannot verify the test process on this platform")
    }
}

fn jdwp_option(port: u16) -> String {
    format!("-agentlib:jdwp=transport=dt_socket,server=y,suspend=y,address=127.0.0.1:{port}")
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
impl TestRequest {
    // Surefire 3.5.2 reads fork stdout in protocol frames. With suspend=y the
    // final bytes of the JDWP announcement can remain buffered until attach.
    // Keep the launcher alive and check the listener inside its process group.
    pub(super) async fn owned_debug_port(
        &self,
        group: u32,
        executor: &gpui::BackgroundExecutor,
    ) -> Result<u16> {
        let expected = self.debug_port.context("Missing JDWP configuration")?;
        let java = self.java.canonicalize()?;
        let directory = self.module.canonicalize()?;
        let agent = jdwp_option(expected);
        loop {
            executor.timer(std::time::Duration::from_millis(300)).await;
            let ports = owned_listeners(group, &java, &directory, &agent).await?;
            ensure!(ports.len() <= 1, "Ambiguous JVM test listeners");
            if let Some(port) = ports.first().copied() {
                ensure!(
                    port != 0 && (expected == 0 || port == expected),
                    "Unexpected JDWP port"
                );
                return Ok(port);
            }
        }
    }
}

#[cfg(target_os = "macos")]
async fn owned_listeners(
    group: u32,
    java: &Path,
    directory: &Path,
    agent: &str,
) -> Result<Vec<u16>> {
    async fn query(tool: &str, args: &[&str]) -> Result<zeroize::Zeroizing<Vec<u8>>> {
        let output = smol::process::Command::new(tool)
            .env_clear()
            .args(args)
            .kill_on_drop(true)
            .stderr(std::process::Stdio::null())
            .output()
            .await
            .map_err(|_| anyhow!("Cannot verify the Maven test process"))?;
        let mut bytes = zeroize::Zeroizing::new(output.stdout);
        ensure!(bytes.len() <= 512 * 1024, "Too much process information");
        if !output.status.success() {
            ensure!(
                output.status.code() == Some(1),
                "Cannot inspect the Maven process group"
            );
            bytes.clear();
        }
        Ok(bytes)
    }
    const LSOF: &str = "/usr/sbin/lsof";
    let group_flag = format!("-g{group}");
    let listing = query(
        LSOF,
        &[
            "-nP",
            "-a",
            &group_flag,
            "-iTCP@127.0.0.1",
            "-sTCP:LISTEN",
            "-Fpgcn",
        ],
    )
    .await?;
    let mut ports = Vec::new();
    let text = std::str::from_utf8(&listing).context("Invalid Maven process information")?;
    for (pid, port) in loopback_listeners(text, group) {
        let process = format!("-p{pid}");
        let paths = query(
            LSOF,
            &[
                "-nP",
                "-a",
                &group_flag,
                &process,
                "-d",
                "txt,cwd",
                "-Fpgnf",
            ],
        )
        .await?;
        let Ok(paths) = std::str::from_utf8(&paths) else {
            continue;
        };
        if !paths.contains(&format!("\nfcwd\nn{}\n", directory.display()))
            || !paths.contains(&format!("\nftxt\nn{}\n", java.display()))
        {
            continue;
        }
        // Do not retain or log command lines. Only the already identified
        // child may be inspected, never a machine-wide process listing.
        let args = query(
            "/bin/ps",
            &[
                "-ww",
                "-p",
                &pid.to_string(),
                "-o",
                "pgid=",
                "-o",
                "command=",
            ],
        )
        .await?;
        let Ok(args) = std::str::from_utf8(&args) else {
            continue;
        };
        if let Some(command) = args.trim_start().strip_prefix(&format!("{group} "))
            && command
                .trim_start()
                .starts_with(&format!("{} ", java.display()))
            && is_test_fork(command, agent)
        {
            ports.push(port);
        }
    }
    Ok(ports)
}

#[cfg(any(test, target_os = "macos", target_os = "linux"))]
fn is_test_fork(command: &str, agent: &str) -> bool {
    // Linux retains argument boundaries. macOS ps flattens them, including
    // spaces in the path to a module's temporary bootstrap JAR.
    let delimited = command.contains('\0');
    let separator = if delimited { '\0' } else { ' ' };
    let jar_option = if delimited { "\0-jar\0" } else { " -jar " };
    let Some((options, launch)) = command.split_once(jar_option) else {
        let mut arguments = command.split(separator);
        return arguments.any(|argument| argument == agent)
            && arguments
                .any(|argument| argument == "org.apache.maven.surefire.booter.ForkedBooter");
    };
    if !options.split(separator).any(|argument| argument == agent) {
        return false;
    }
    let stem = if delimited {
        launch
            .split('\0')
            .next()
            .and_then(|jar| jar.strip_suffix(".jar"))
    } else {
        launch
            .split_once(".jar")
            .and_then(|(path, rest)| (rest.is_empty() || rest.starts_with(' ')).then_some(path))
    };
    let Some(tag) = stem
        .and_then(|path| Path::new(path).file_name())
        .and_then(|name| name.to_str())
        .and_then(|name| name.strip_prefix("surefirebooter"))
    else {
        return false;
    };
    // Surefire 2.x appends a numeric temporary-file ID directly. Newer
    // versions use a dash and a timestamp with optional fork identifiers.
    let number = |part: &str| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit());
    match tag.strip_prefix('-') {
        Some(stamp) => stamp.split(['-', '_']).all(number),
        None => number(tag),
    }
}

#[cfg(target_os = "linux")]
async fn owned_listeners(
    group: u32,
    java: &Path,
    directory: &Path,
    agent: &str,
) -> Result<Vec<u16>> {
    proc_listeners(Path::new("/proc"), group, java, directory, agent)
}

#[cfg(any(target_os = "linux", all(test, unix)))]
fn proc_listeners(
    proc: &Path,
    group: u32,
    java: &Path,
    directory: &Path,
    agent: &str,
) -> Result<Vec<u16>> {
    use std::{
        fs,
        io::{BufRead as _, BufReader},
    };
    let mut ports = Vec::new();
    let mut pending = vec![group];
    let mut visited = BTreeSet::new();
    let mut remaining = 4096usize;
    while let Some(pid) = pending.pop() {
        if !visited.insert(pid) {
            continue;
        }
        ensure!(visited.len() <= 256, "Too many Maven descendants");
        let process = proc.join(pid.to_string());
        let Ok(stat) = fs::read_to_string(process.join("stat")) else {
            continue;
        };
        let Some((_, fields)) = stat.rsplit_once(") ") else {
            continue;
        };
        let mut ids = fields.split_ascii_whitespace().skip(2);
        if !ids.next().is_some_and(|id| id.parse().ok() == Some(group))
            || !ids.next().is_some_and(|id| id.parse().ok() == Some(group))
        {
            continue;
        }
        // A JVM can fork from any of its threads. Follow only the launcher's
        // descendants, never enumerate unrelated PIDs or read their arguments.
        if let Ok(threads) = fs::read_dir(process.join("task")) {
            for thread in threads {
                remaining = remaining.checked_sub(1).context("Too many Maven threads")?;
                if let Ok(children) = fs::read_to_string(thread?.path().join("children")) {
                    pending.extend(
                        children
                            .split_ascii_whitespace()
                            .filter_map(|id| id.parse::<u32>().ok()),
                    );
                    ensure!(pending.len() <= 256, "Too many Maven children");
                }
            }
        }
        if pid == group
            || fs::read_link(process.join("exe")).as_deref().ok() != Some(java)
            || fs::read_link(process.join("cwd")).as_deref().ok() != Some(directory)
        {
            continue;
        }
        let Ok(file) = fs::File::open(process.join("cmdline")) else {
            continue;
        };
        let mut command = zeroize::Zeroizing::new(String::new());
        if file.take(512 * 1024).read_to_string(&mut command).is_err()
            || !is_test_fork(&command, agent)
        {
            continue;
        }
        drop(command);
        let mut owned = BTreeSet::new();
        for (index, fd) in fs::read_dir(process.join("fd"))?.enumerate() {
            ensure!(index < 8192, "Too many test JVM descriptors");
            if let Ok(target) = fs::read_link(fd?.path())
                && let Some(inode) = target
                    .to_str()
                    .and_then(|path| path.strip_prefix("socket:["))
                    .and_then(|path| path.strip_suffix(']'))
            {
                owned.insert(inode.to_owned());
            }
        }
        // Kernel socket tables are shared by the network namespace. Match the
        // verified fork's descriptor inode before decoding an endpoint.
        for table in ["net/tcp", "net/tcp6"] {
            let Ok(file) = fs::File::open(process.join(table)) else {
                continue;
            };
            for row in BufReader::new(file).lines().take(65_536) {
                let row = row?;
                let mut fields = row.split_ascii_whitespace();
                if !fields
                    .clone()
                    .nth(9)
                    .is_some_and(|inode| owned.contains(inode))
                {
                    continue;
                }
                let Some((host, port)) = fields.nth(1).and_then(|address| address.split_once(':'))
                else {
                    continue;
                };
                if fields.nth(1) == Some("0A")
                    && matches!(host, "0100007F" | "0000000000000000FFFF00000100007F")
                {
                    ports.push(u16::from_str_radix(port, 16)?);
                }
            }
        }
    }
    Ok(ports)
}

#[cfg(any(test, target_os = "macos"))]
fn loopback_listeners(text: &str, group: u32) -> Vec<(u32, u16)> {
    let mut listeners = Vec::new();
    let mut process = None;
    let mut owned = false;
    let mut java = false;
    for line in text.lines() {
        if let Some(value) = line.strip_prefix('p') {
            process = value
                .parse::<u32>()
                .ok()
                .filter(|pid| *pid > 1 && *pid != group);
            owned = false;
            java = false;
        } else if let Some(value) = line.strip_prefix('g') {
            owned = value.parse::<u32>().ok() == Some(group);
        } else if let Some(name) = line.strip_prefix('c') {
            java = name == "java";
        } else if let Some(pid) = process
            && owned
            && java
            && let Some(port) = line
                .strip_prefix("n127.0.0.1:")
                .and_then(|value| value.parse::<u16>().ok())
        {
            listeners.push((pid, port));
        }
    }
    listeners
}

pub(super) struct Reports<'a> {
    request: &'a TestRequest,
    directory: Directory,
    suffix: String,
}

impl Reports<'_> {
    fn output_directory(&self) -> Result<Option<Directory>> {
        let Some(target) = self.directory.child("target")? else {
            return Ok(None);
        };
        target.child(if self.request.integration {
            "failsafe-reports"
        } else {
            "surefire-reports"
        })
    }

    pub(super) fn finish(self, status: Result<()>) -> TestReport {
        let process_failed = status.is_err();
        let mut error = status.err().map(|error| error.to_string());
        let mut cases = Vec::new();
        let result = self.read(&mut cases);
        let complete = matches!(
            result,
            Ok(TestOutcome::Failed | TestOutcome::Passed | TestOutcome::AllSkipped)
        );
        let mut outcome = match result {
            Ok(outcome) => outcome,
            Err(reason) => {
                error = Some(match error {
                    Some(error) => format!("{error}. {reason}"),
                    None => reason.to_string(),
                });
                TestOutcome::MissingReport
            }
        };
        if process_failed
            || (matches!(outcome, TestOutcome::MissingReport | TestOutcome::Truncated)
                && cases
                    .iter()
                    .any(|case| matches!(case.status, TestStatus::Failed | TestStatus::Error)))
        {
            outcome = TestOutcome::Failed;
        }
        if error.is_none() {
            error = match outcome {
                TestOutcome::AllSkipped => Some("All tests skipped".into()),
                TestOutcome::NoTarget => Some("No tests ran".into()),
                TestOutcome::Truncated => Some("Test report truncated".into()),
                _ => None,
            };
        }
        TestReport {
            success: outcome == TestOutcome::Passed,
            cases,
            error,
            outcome,
            complete,
            retry: None,
            invocation_run: false,
        }
    }

    fn read(&self, cases: &mut Vec<TestCase>) -> Result<TestOutcome> {
        const MISSING: &str = "Maven produced no matching XML test report for this run";
        let directory = self.output_directory()?.context(MISSING)?;
        let suffix = format!("-{}.xml", self.suffix);
        let Some(names) = directory.matching_names(65_536, |name| {
            name.starts_with("TEST-") && name.ends_with(&suffix)
        })?
        else {
            return Ok(TestOutcome::Truncated);
        };
        ensure!(!names.is_empty(), MISSING);
        if names.len() > 2048 {
            return Ok(TestOutcome::Truncated);
        }
        let mut remaining = 64 * 1024 * 1024u64;
        let mut selection = Selection::new(&self.request.selectors);
        for name in names {
            let file = directory.regular_file(&name)?.context(MISSING)?;
            let limit = remaining.min(8 * 1024 * 1024);
            if file.metadata()?.len() > limit {
                return Ok(TestOutcome::Truncated);
            }
            let mut xml = String::new();
            file.take(limit + 1).read_to_string(&mut xml)?;
            if xml.len() as u64 > limit {
                return Ok(TestOutcome::Truncated);
            }
            remaining -= xml.len() as u64;
            // Some XML errors quote the input, which can include system properties.
            let parsed = parse_cases(&xml, &self.suffix, &mut selection)
                .map_err(|_| anyhow!("Invalid or unexpected Maven test report"))?;
            if cases.len() + parsed.len() > MAX_CASES {
                return Ok(TestOutcome::Truncated);
            }
            cases.extend(parsed);
        }
        if cases.is_empty() {
            return Ok(TestOutcome::NoTarget);
        }
        ensure!(
            selection.missing.is_empty(),
            "Maven did not report every selected test"
        );
        Ok(cases.iter().fold(TestOutcome::AllSkipped, |outcome, case| {
            outcome.merge(match case.status {
                TestStatus::Passed => TestOutcome::Passed,
                TestStatus::Failed | TestStatus::Error => TestOutcome::Failed,
                TestStatus::Skipped => TestOutcome::AllSkipped,
            })
        }))
    }
}

const MAX_CASES: usize = 100_000;

struct Selection<'a> {
    requested: BTreeSet<&'a str>,
    missing: BTreeSet<&'a str>,
}

impl<'a> Selection<'a> {
    fn new(selectors: &'a [String]) -> Self {
        let requested: BTreeSet<_> = selectors.iter().map(String::as_str).collect();
        Self {
            missing: requested.clone(),
            requested,
        }
    }

    fn record(&mut self, class: &str, name: &str) -> Result<()> {
        if let Some(method) = reported_method(name) {
            let selector = format!("{class}#{method}");
            if self.requested.contains(selector.as_str()) {
                self.missing.remove(selector.as_str());
                return Ok(());
            }
        }
        let mut enclosing = class;
        loop {
            if self.requested.contains(enclosing) {
                self.missing.remove(enclosing);
                return Ok(());
            }
            let (outer, nested) = enclosing
                .rsplit_once('$')
                .context("Unexpected test class")?;
            ensure!(!nested.contains('.'));
            enclosing = outer;
        }
    }
}

fn failure_line(class: &str, trace: &str) -> Option<u32> {
    let outer = class.rsplit('.').next()?.split('$').next()?;
    let filename = format!("{outer}.java");
    trace.lines().find_map(|frame| {
        let frame = frame.trim().strip_prefix("at ")?;
        let (call, source) = frame.strip_suffix(')')?.split_once('(')?;
        let (owner, _) = call.rsplit_once('.')?;
        let (file, line) = source.rsplit_once(':')?;
        if owner.rsplit('/').next()? != class || file != filename {
            return None;
        }
        line.parse().ok().filter(|line| *line > 0)
    })
}

fn parse_cases(xml: &str, suffix: &str, selection: &mut Selection<'_>) -> Result<Vec<TestCase>> {
    ensure!(!xml.contains('\0'));
    let mut reader = Reader::from_str(xml);
    reader.config_mut().expand_empty_elements = true;
    reader.config_mut().check_comments = true;
    let marker = format!("({suffix})");
    let mut cases = Vec::new();
    let mut case: Option<TestCase> = None;
    let mut trace = String::new();
    let mut reading_trace = false;
    let mut depth = 0usize;
    let mut closed = false;
    let mut declared = false;
    let mut total = None;
    let mut failures = None;
    let mut errors = None;
    let mut skipped = None;
    loop {
        let mut append = |value: &str| -> Result<()> {
            ensure!(depth > 0 || value.trim().is_empty());
            if reading_trace && depth == 3 && trace.len() < 256 * 1024 {
                let available = (256 * 1024 - trace.len()).min(value.len());
                trace.push_str(&value[..value.floor_char_boundary(available)]);
            }
            Ok(())
        };
        match reader.read_event()? {
            Event::Start(tag) => {
                ensure!(!closed && depth < 32 && tag.len() <= 512 * 1024);
                depth += 1;
                let mut name = None;
                let mut class = None;
                let mut time = None;
                let mut message = None;
                let mut kind = None;
                for (index, attribute) in tag.attributes().enumerate() {
                    ensure!(index < 64);
                    let attribute = attribute?;
                    let value = attribute.decoded_and_normalized_value_with(
                        XmlVersion::Implicit1_0,
                        reader.decoder(),
                        1,
                        quick_xml::escape::resolve_xml_entity,
                    )?;
                    match attribute.key.as_ref() {
                        b"name" => name = Some(value),
                        b"classname" => class = Some(value),
                        b"time" => time = Some(value),
                        b"message" => message = Some(value),
                        b"type" => kind = Some(value),
                        b"tests" if depth == 1 => total = Some(value.parse::<usize>()?),
                        b"failures" if depth == 1 => failures = Some(value.parse::<usize>()?),
                        b"errors" if depth == 1 => errors = Some(value.parse::<usize>()?),
                        b"skipped" if depth == 1 => skipped = Some(value.parse::<usize>()?),
                        _ => {}
                    }
                }
                match (depth, tag.name().as_ref()) {
                    (1, b"testsuite") => {
                        ensure!(name.is_some_and(|value| value.ends_with(&marker)));
                    }
                    (1, _) => bail!("Unexpected test report root"),
                    (2, b"testcase") => {
                        ensure!(cases.len() < MAX_CASES);
                        let class = class
                            .as_deref()
                            .and_then(|value| value.strip_suffix(&marker))
                            .context("Missing test class suffix")?;
                        let name = name.context("Missing test name")?;
                        ensure!(
                            class.len() <= 1024
                                && class.split('.').all(identifier)
                                && !name.is_empty()
                                && name.len() <= 2048
                                && !name.chars().any(char::is_control)
                        );
                        selection.record(class, &name)?;
                        let seconds = time.as_deref().unwrap_or("0").parse::<f64>()?;
                        ensure!((0.0..=u32::MAX as f64).contains(&seconds));
                        case = Some(TestCase {
                            class: class.to_owned(),
                            name: name.into_owned(),
                            status: TestStatus::Passed,
                            duration_ms: (seconds * 1000.0).round() as u64,
                            message: None,
                            line: None,
                        });
                    }
                    (3, state @ (b"failure" | b"error" | b"skipped")) if case.is_some() => {
                        let current = case.as_mut().context("Missing test case")?;
                        ensure!(current.status == TestStatus::Passed);
                        current.status = match state {
                            b"failure" => TestStatus::Failed,
                            b"error" => TestStatus::Error,
                            _ => TestStatus::Skipped,
                        };
                        current.message = message
                            .filter(|value| !value.trim().is_empty())
                            .or(kind)
                            .map(|value| {
                                value
                                    .chars()
                                    .filter(|ch| !ch.is_control() || *ch == '\n')
                                    .take(4096)
                                    .collect()
                            });
                        reading_trace = current.status != TestStatus::Skipped;
                    }
                    _ => {}
                }
            }
            Event::End(_) => {
                if depth == 3 && reading_trace {
                    let current = case.as_mut().context("Missing test case")?;
                    current.line = failure_line(&current.class, &trace);
                    trace.clear();
                    reading_trace = false;
                }
                if depth == 2
                    && let Some(current) = case.take()
                {
                    cases.push(current);
                }
                depth = depth.checked_sub(1).context("Missing opening tag")?;
                closed = depth == 0;
            }
            Event::Text(text) => append(&text.decode()?)?,
            Event::CData(text) if depth > 0 => append(&text.decode()?)?,
            Event::GeneralRef(reference) if depth > 0 => {
                if let Some(ch) = reference.resolve_char_ref()? {
                    append(ch.encode_utf8(&mut [0; 4]))?;
                } else {
                    append(
                        quick_xml::escape::resolve_xml_entity(&reference.decode()?)
                            .context("Unexpected XML entity")?,
                    )?;
                }
            }
            Event::Decl(_) if depth == 0 && !closed && !declared => declared = true,
            Event::Comment(_) => {}
            Event::Eof => break,
            _ => bail!("Unsupported test report XML"),
        }
    }
    ensure!(closed);
    let count = |status| cases.iter().filter(|case| case.status == status).count();
    ensure!(
        total.is_none_or(|value| value == cases.len())
            && failures.is_none_or(|value| value == count(TestStatus::Failed))
            && errors.is_none_or(|value| value == count(TestStatus::Error))
            && skipped.is_none_or(|value| value == count(TestStatus::Skipped)),
        "Maven test suite totals disagree with the reported cases"
    );
    Ok(cases)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, path::Path};

    fn request(root: &Path) -> TestRequest {
        TestRequest {
            module: root.join("app"),
            selectors: vec!["sample.AppTest#check".into()],
            java: root.join("bin/java"),
            integration: false,
            debug_port: None,
            platform: None,
        }
    }

    #[test]
    fn exact_selectors_only() {
        let mut run = request(&env::temp_dir());
        for valid in ["sample.AppTest#check", "pkg.Outer$Nested", "包.类#方法"] {
            run.selectors = vec![valid.into()];
            assert!(run.validate().is_ok(), "{valid}");
        }
        for invalid in [
            "",
            "-Dtest=foo",
            "foo.*",
            "Foo#x+all",
            "foo/bar",
            "x..Y",
            "X#test#other",
            "X#x,Other",
            "X#x\n",
            "!Bad",
            "%regex[.*]",
            "Foo#",
            "1.Bad",
        ] {
            run.selectors = vec![invalid.into()];
            assert!(run.validate().is_err(), "{invalid}");
        }
    }

    #[test]
    fn only_enable_debug_when_process_ownership_can_be_verified() {
        let mut run = request(&env::temp_dir());
        assert!(run.validate().is_ok());
        run.debug_port = Some(0);
        assert_eq!(
            run.validate().is_ok(),
            cfg!(any(target_os = "macos", target_os = "linux"))
        );
    }

    #[test]
    fn surefire_debug_recognizes_bootstrap_jars_across_maven_projects() {
        let agent = jdwp_option(0);
        for name in [
            "surefirebooter2965989345494026869.jar",
            "surefirebooter-20261230035629_114-3.jar",
        ] {
            let jar = format!("/sample project/library/target/surefire/{name}");
            assert!(
                is_test_fork(&format!("java {agent} -jar {jar} args"), &agent),
                "{name}"
            );
            assert!(
                is_test_fork(&format!("java\0{agent}\0-jar\0{jar}\0args\0"), &agent),
                "{name}"
            );
        }
        assert!(is_test_fork(
            &format!("java {agent} -cp classes org.apache.maven.surefire.booter.ForkedBooter args"),
            &agent
        ));
    }

    #[test]
    fn surefire_debug_rejects_unrelated_jar_names_and_arguments() {
        let agent = jdwp_option(0);
        for command in [
            "java AGENT -jar app.jar surefirebooter-1.jar",
            "java AGENT -jar /surefirebooter-1.jar/app.jar",
            "java AGENT -jar app.jar org.apache.maven.surefire.booter.ForkedBooter",
            "java AGENT -jar notsurefirebooter-1.jar",
            "java AGENT -jar surefirebooter.jar",
            "java AGENT -jar surefirebooterXYZ.jar",
            "java AGENT -jar surefirebooter-.jar",
            "java AGENT -jar surefirebooter123.jar.bak",
            "java -jar surefirebooter-1.jar AGENT",
            "java AGENT -Dname=surefirebooter-1.jar -jar app.jar",
            "java AGENT org.apache.maven.surefire.booter.ForkedBooterExtra",
            "java\0AGENT\0-jar\0app.jar\0surefirebooter123.jar\0",
        ] {
            assert!(
                !is_test_fork(&command.replace("AGENT", &agent), &agent),
                "{command}"
            );
        }
    }

    #[test]
    fn listener_requires_the_child_group_localhost_and_suspended_test_fork() {
        let listing = "p7\ng7\ncjava\nn127.0.0.1:10000\np8\ng8\ncjava\nn127.0.0.1:10001\np9\ng7\ncjava\nn*:20000\nn127.0.0.1:10002\np10\ng7\ncother\nn127.0.0.1:10003\n";
        assert_eq!(loopback_listeners(listing, 7), [(9, 10002)]);
        let agent = jdwp_option(0);
        assert!(is_test_fork(
            &format!("java {agent} -jar surefirebooter-1.jar"),
            &agent
        ));
        assert!(!is_test_fork(
            &format!("java {agent} -jar application.jar"),
            &agent
        ));
        assert!(!is_test_fork(
            &format!("java {agent}123 -jar surefirebooter-1.jar"),
            &agent
        ));
    }

    #[cfg(unix)]
    #[test]
    fn proc_listener_requires_a_matching_child_jvm_and_socket_inode() -> Result<()> {
        use std::os::unix::fs::symlink;
        let temp = tempfile::tempdir()?;
        let proc = temp.path();
        let java = proc.join("jdk/bin/java");
        let module = proc.join("app");
        let agent = jdwp_option(0);
        fs::create_dir_all(proc.join("10/task/12"))?;
        fs::write(proc.join("10/stat"), "10 (java) S 1 10 10")?;
        fs::write(proc.join("10/task/12/children"), "13")?;
        fs::create_dir_all(proc.join("13/net"))?;
        fs::create_dir_all(proc.join("13/fd"))?;
        fs::write(proc.join("13/stat"), "13 (java) S 10 10 10")?;
        fs::write(
            proc.join("13/cmdline"),
            format!("java\0{agent}\0-jar\0surefirebooter-1.jar\0"),
        )?;
        symlink(&java, proc.join("13/exe"))?;
        symlink(&module, proc.join("13/cwd"))?;
        symlink("socket:[132]", proc.join("13/fd/6"))?;
        fs::write(
            proc.join("13/net/tcp"),
            "0: 0100007F:E001 remote 0A a b c d e 130\n1: 0100007F:E002 remote 0A a b c d e 132\n",
        )?;
        assert_eq!(proc_listeners(proc, 10, &java, &module, &agent)?, [0xe002]);
        assert!(proc_listeners(proc, 10, &java, &module, &jdwp_option(3000))?.is_empty());
        assert!(proc_listeners(proc, 10, &module, &module, &agent)?.is_empty());
        fs::write(proc.join("13/stat"), "13 (java) S 10 13 13")?;
        assert!(proc_listeners(proc, 10, &java, &module, &agent)?.is_empty());
        Ok(())
    }

    #[test]
    fn plugin_goals_and_fork_jdk_are_specific_to_the_selected_module() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().join("reactor");
        let mut tests = request(&root);
        fs::create_dir_all(&tests.module)?;
        fs::write(tests.module.join("pom.xml"), "<project/>")?;
        let home = crate::java_runtime::tests::jdk(&temp.path().join("jdk with spaces"), "21")?;
        tests.java = home.join(format!("bin/java{}", env::consts::EXE_SUFFIX));
        let mut maven = Request {
            worktree: root.clone().into(),
            directory: root.clone(),
            config: Default::default(),
            java: Default::default(),
            excluded_roots: vec![root.clone()],
            offline: true,
            profiles: Default::default(),
            operation: Operation::Import,
        };
        let mut previous = None;
        maven.config.test_reruns = Some(2);
        maven.config.trim_test_stack_trace = Some(false);
        for (integration, property, plugin) in
            [(false, "test", "surefire"), (true, "it.test", "failsafe")]
        {
            tests.integration = integration;
            tests.debug_port = cfg!(any(target_os = "macos", target_os = "linux")).then_some(0);
            let mut command = Command::new("mvn");
            let reports = tests.prepare(&mut command, "g:app", &maven)?;
            assert_ne!(previous.as_ref(), Some(&reports.suffix));
            previous = Some(reports.suffix.clone());
            let args: Vec<_> = command
                .get_args()
                .map(|arg| arg.to_string_lossy().into_owned())
                .collect();
            assert!(
                args.windows(4)
                    .any(|args| args == ["-pl", "g:app", "-am", "test-compile"])
            );
            assert!(args.contains(&format!("-D{property}=sample.AppTest#check")));
            assert!(args.contains(&format!("-D{plugin}.failIfNoSpecifiedTests=false")));
            assert!(args.contains(&format!("-Dsurefire.reportNameSuffix={}", reports.suffix)));
            assert!(args.contains(&format!("-Djvm={}", tests.java.display())));
            assert_eq!(args.contains(&format!("-Dmaven.{plugin}.debug=-agentlib:jdwp=transport=dt_socket,server=y,suspend=y,address=127.0.0.1:0")), tests.debug_port.is_some());
            assert!(args.iter().any(|arg| arg == "-DforkCount=1"));
            assert_eq!(args.iter().any(|arg| arg == "failsafe:verify"), integration);
            assert_eq!(args.iter().any(|arg| arg == "surefire:test"), !integration);
            assert!(!args.iter().any(|arg| arg == "verify" || arg == "test"));
            let retry = format!("-D{plugin}.rerunFailingTestsCount=2");
            assert_eq!(args.contains(&retry), tests.debug_port.is_none());
            assert!(args.iter().any(|arg| arg == "-DtrimStackTrace=false"));
            tests.debug_port = None;
            let mut command = Command::new("mvn");
            tests.prepare(&mut command, "g:app", &maven)?;
            assert!(command.get_args().any(|arg| arg == retry.as_str()));
        }
        let mut command = Command::new("mvn");
        maven.config.test_reruns = Some(11);
        assert!(tests.prepare(&mut command, "g:app", &maven).is_err());
        maven.config.test_reruns = None;
        assert!(tests.prepare(&mut command, "g:app,other", &maven).is_err());
        let local = crate::java_runtime::tests::jdk(&root.join("sdk"), "21")?;
        tests.java = local.join(format!("bin/java{}", env::consts::EXE_SUFFIX));
        assert!(tests.prepare(&mut command, "g:app", &maven).is_err());
        Ok(())
    }

    #[test]
    fn junit_and_testng_cases_use_owned_frames_without_properties_or_output() -> Result<()> {
        let selectors = vec!["sample.AppTest#check".into(), "other.Outer".into()];
        let mut selection = Selection::new(&selectors);
        let cases = parse_cases(
            r#"<?xml version="1.0"?>
            <testsuite name="TestSuite(run)">
              <properties><property name="HOME" value="private-marker"/></properties>
              <testcase classname="sample.AppTest(run)" name="check(String)[1]" time="0.162">
                <failure type="AssertionError" message="Expected &lt;true&gt;&#10;Actual false"><![CDATA[
                  at other.AppTest.check(AppTest.java:5)
                  at sample.AppTest.check(Other.java:6)
                  at sample.AppTest.check(AppTest.java:22)
                ]]></failure>
                <system-err><![CDATA[private-marker]]></system-err>
              </testcase>
              <testcase classname="sample.AppTest(run)" name="check(String)[2]"/>
              <testcase classname="other.Outer$Nested(run)" name="broken">
                <error type="NullPointerException">at mod/other.Outer$Nested.broken(Outer.java:42)</error>
              </testcase>
              <testcase classname="other.Outer(run)" name="ignored"><skipped/></testcase>
              <system-out>private-marker<testcase name="hidden" classname="sample.AppTest(run)"/></system-out>
            </testsuite>"#,
            "run",
            &mut selection,
        )?;
        assert!(selection.missing.is_empty());
        let [failure, pass, error, skipped] = cases.as_slice() else {
            bail!("Unexpected test count")
        };
        assert_eq!(failure.status, TestStatus::Failed);
        assert_eq!(failure.duration_ms, 162);
        assert_eq!(failure.class, "sample.AppTest");
        assert_eq!(failure.name, "check(String)[1]");
        assert_eq!(failure.line, Some(22));
        assert_eq!(
            failure.message.as_deref(),
            Some("Expected <true>\nActual false")
        );
        assert_eq!(pass.status, TestStatus::Passed);
        assert_eq!(error.status, TestStatus::Error);
        assert_eq!(error.line, Some(42));
        assert_eq!(skipped.status, TestStatus::Skipped);
        assert!(!format!("{cases:?}").contains("private-marker"));
        Ok(())
    }

    const XML: &str = r#"<testsuite name="sample.AppTest(run)">
        <testcase classname="sample.AppTest(run)" name="check" time="0.1"/>
    </testsuite>"#;

    #[test]
    fn parameterized_method_preserves_the_surefire_suffix_and_rejects_lookalikes() -> Result<()> {
        let selectors = vec!["sample.AppTest#check".into()];
        for name in [
            "check{int}[2]",
            "check{java.lang.String, int[]}[1]",
            "check(int)[3]",
            "check[1]",
            "check",
        ] {
            let mut selection = Selection::new(&selectors);
            let cases = parse_cases(&XML.replace("check", name), "run", &mut selection)?;
            assert!(selection.missing.is_empty());
            assert_eq!(cases.first().context("reported invocation")?.name, name);
        }
        for invalid in [
            "checkMore{int}[1]",
            "check{int}[1]suffix",
            "check{int",
            "check{int}#other",
            "check[1],all",
            "check()extra",
        ] {
            assert!(
                parse_cases(
                    &XML.replace("check", invalid),
                    "run",
                    &mut Selection::new(&selectors)
                )
                .is_err(),
                "{invalid}"
            );
        }
        Ok(())
    }

    #[test]
    fn unexpected_entities_classes_methods_and_malformed_reports_are_rejected() {
        let selectors = vec!["sample.AppTest#check".into()];
        for bad in [
            format!(r#"<!DOCTYPE testsuite [<!ENTITY bad SYSTEM "file:///invalid">]>{XML}"#),
            XML.replace("check", "check&bad;"),
            XML.replace("</testsuite>", "&bad;</testsuite>"),
            XML.replace("AppTest(run)", "AppTest(stale)"),
            XML.replace("sample.AppTest", "other.AppTest"),
            XML.replace("check", "other"),
            XML.replace("0.1", "NaN"),
            XML.replace("</testsuite>", ""),
            format!("{XML}{XML}"),
        ] {
            assert!(parse_cases(&bad, "run", &mut Selection::new(&selectors)).is_err());
        }
    }

    fn reports(request: &TestRequest) -> Result<Reports<'_>> {
        Ok(Reports {
            request,
            directory: archive::module_directory(&request.module, &request.module)?,
            suffix: "run".into(),
        })
    }

    #[test]
    fn skipped_only_report_does_not_prove_execution() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let tests = request(temp.path());
        let target = tests.module.join("target/surefire-reports");
        fs::create_dir_all(&target)?;
        fs::write(
            target.join("TEST-sample.AppTest-run.xml"),
            XML.replace("/>", "><skipped/></testcase>"),
        )?;
        let report = reports(&tests)?.finish(Ok(()));
        assert_eq!(report.cases.len(), 1);
        assert!(!report.success);
        assert_eq!(report.outcome(), TestOutcome::AllSkipped);
        let file = target.join("TEST-sample.AppTest-run.xml");
        fs::write(
            &file,
            r#"<testsuite name="sample.AppTest(run)" tests="0"/>"#,
        )?;
        assert_eq!(
            reports(&tests)?.finish(Ok(())).outcome(),
            TestOutcome::NoTarget
        );
        fs::write(&file, XML.replace("</testsuite>", r#"<testcase classname="sample.AppTest(run)" name="check[1]"><skipped/></testcase></testsuite>"#))?;
        assert_eq!(
            reports(&tests)?.finish(Ok(())).outcome(),
            TestOutcome::Passed
        );
        let cancelled = TestReport::cancelled();
        assert!(!cancelled.success);
        assert_eq!(cancelled.outcome(), TestOutcome::Cancelled);
        Ok(())
    }

    #[test]
    fn incomplete_suite_or_unreported_failure_does_not_pass() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let tests = request(temp.path());
        let target = tests.module.join("target/surefire-reports");
        fs::create_dir_all(&target)?;
        for counts in [
            r#"tests="2""#,
            r#"failures="1""#,
            r#"errors="1""#,
            r#"skipped="1""#,
        ] {
            fs::write(
                target.join("TEST-sample.AppTest-run.xml"),
                XML.replace("<testsuite ", &format!("<testsuite {counts} ")),
            )?;
            assert!(!reports(&tests)?.finish(Ok(())).success, "{counts}");
        }
        Ok(())
    }

    #[test]
    fn report_collection_does_not_mix_invocations_modules_or_plugins() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let tests = request(temp.path());
        let target = tests.module.join("target/surefire-reports");
        fs::create_dir_all(&target)?;
        fs::write(target.join("TEST-sample.AppTest-old.xml"), XML)?;
        for other in [
            tests.module.join("target/failsafe-reports"),
            temp.path().join("sibling/target/surefire-reports"),
        ] {
            fs::create_dir_all(&other)?;
            fs::write(other.join("TEST-sample.AppTest-run.xml"), XML)?;
        }
        let missing = reports(&tests)?.finish(Ok(()));
        assert!(!missing.success && missing.cases.is_empty());
        assert_eq!(missing.outcome(), TestOutcome::MissingReport);
        let current = target.join("TEST-sample.AppTest-run.xml");
        fs::write(&current, XML)?;
        let report = reports(&tests)?.finish(Err(anyhow!("Maven failed")));
        assert!(!report.success && report.cases.len() == 1);
        assert_eq!(report.outcome(), TestOutcome::Failed);
        assert_eq!(report.error.as_deref(), Some("Maven failed"));
        assert!(reports(&tests)?.finish(Ok(())).success);
        fs::File::create(current)?.set_len(8 * 1024 * 1024 + 1)?;
        let report = reports(&tests)?.finish(Ok(()));
        assert!(!report.success);
        assert_eq!(report.outcome(), TestOutcome::Truncated);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn report_collection_rejects_hard_links_and_linked_parents() -> Result<()> {
        use std::os::unix::fs::symlink;
        let temp = tempfile::tempdir()?;
        let mut tests = request(temp.path());
        let outside = temp.path().join("outside");
        let target = tests.module.join("target/surefire-reports");
        fs::create_dir_all(&target)?;
        fs::create_dir_all(&outside)?;
        let name = "TEST-sample.AppTest-run.xml";
        fs::write(outside.join(name), XML)?;
        fs::hard_link(outside.join(name), target.join(name))?;
        assert!(!reports(&tests)?.finish(Ok(())).success);
        fs::remove_file(target.join(name))?;
        symlink(outside.join(name), target.join(name))?;
        assert!(!reports(&tests)?.finish(Ok(())).success);
        tests.module = temp.path().join("second");
        fs::create_dir_all(tests.module.join("target"))?;
        symlink(&outside, tests.module.join("target/surefire-reports"))?;
        assert!(!reports(&tests)?.finish(Ok(())).success);
        let link = temp.path().join("link");
        symlink(&tests.module, &link)?;
        tests.module = link;
        assert!(reports(&tests).is_err());
        Ok(())
    }
}

#[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
mod isolated {
    use super::*;
    use crate::maven::runner::{Completion, Output};
    use collections::HashMap;
    use futures::FutureExt as _;
    use gpui::BackgroundExecutor;
    use std::{
        fs,
        net::{Ipv4Addr, TcpListener},
        path::Path,
        time::Duration,
    };

    fn copy_fixture(source: &Path, destination: &Path) -> Result<()> {
        fs::create_dir_all(destination)?;
        for entry in fs::read_dir(source)? {
            let entry = entry?;
            let kind = entry.file_type()?;
            let output = destination.join(entry.file_name());
            if kind.is_file() {
                fs::copy(entry.path(), output)?;
            } else if kind.is_dir() {
                if entry.file_name() != "target" {
                    copy_fixture(&entry.path(), &output)?;
                }
            } else {
                bail!("Unexpected link in Maven fixture");
            }
        }
        Ok(())
    }

    struct Fixture {
        _scratch: tempfile::TempDir,
        worktree: PathBuf,
        config: settings::MavenSettingsContent,
        java: PathBuf,
        environment: HashMap<String, String>,
        executor: BackgroundExecutor,
    }

    impl Fixture {
        fn new(executor: BackgroundExecutor) -> Result<Self> {
            let required = |name: &str| {
                env::var_os(name)
                    .map(PathBuf::from)
                    .with_context(|| format!("Missing {name}"))
            };
            let source = required("LUMA_JAVA_TEST_FIXTURE")?;
            let scratch = tempfile::tempdir()?;
            let base = scratch.path().canonicalize()?;
            let worktree = base.join("reactor");
            let home = base.join("home");
            let repository = home.join(".m2/repository");
            copy_fixture(&source.join("reactor"), &worktree)?;
            for part in ["home/.m2/repository", "home/.m2/wrapper"] {
                copy_fixture(&source.join(part), &base.join(part))?;
            }
            let settings = home.join(".m2/settings.xml");
            fs::write(
                &settings,
                "<settings><mirrors><mirror><id>public-central</id><url>https://repo.maven.apache.org/maven2</url><mirrorOf>*</mirrorOf></mirror></mirrors></settings>",
            )?;
            let global = home.join("global.xml");
            let toolchains = home.join("toolchains.xml");
            fs::write(&global, "<settings/>")?;
            fs::write(&toolchains, "<toolchains/>")?;
            let runner = inspect_jdk(&required("LUMA_JDK_17")?, std::slice::from_ref(&worktree))?;
            let fork = inspect_jdk(&required("LUMA_JDK_21")?, std::slice::from_ref(&worktree))?;
            ensure!(
                runner.major == 17 && fork.major == 21,
                "Expected JDK 17 and JDK 21"
            );
            let config = settings::MavenSettingsContent {
                use_wrapper: Some(true),
                offline: Some(true),
                local_repository: Some(repository.display().to_string()),
                settings: Some(settings.display().to_string()),
                global_settings: Some(global.display().to_string()),
                toolchains: Some(toolchains.display().to_string()),
                global_toolchains: Some(toolchains.display().to_string()),
                runner_java_home: Some(runner.home.display().to_string()),
                ..Default::default()
            };
            let environment = HashMap::from_iter([
                ("HOME".into(), home.display().to_string()),
                (
                    "MAVEN_USER_HOME".into(),
                    home.join(".m2").display().to_string(),
                ),
                ("MAVEN_SKIP_RC".into(), "1".into()),
                ("MAVEN_ARGS".into(), String::new()),
                ("MAVEN_OPTS".into(), String::new()),
                ("PATH".into(), "/usr/bin:/bin:/usr/sbin:/sbin".into()),
                ("TMPDIR".into(), base.display().to_string()),
                (
                    "JAVA_TOOL_OPTIONS".into(),
                    format!(
                        "-Duser.home={} -Djava.io.tmpdir={} -Djava.awt.headless=true -XX:-UsePerfData -XX:ActiveProcessorCount=3",
                        home.display(),
                        base.display()
                    ),
                ),
            ]);
            Ok(Self {
                _scratch: scratch,
                worktree,
                config,
                java: fork.home.join("bin/java"),
                environment,
                executor,
            })
        }

        async fn run(
            &self,
            module: &str,
            selectors: &[&str],
            integration: bool,
            debug: bool,
        ) -> Result<Option<TestReport>> {
            let (directory, coordinate) = if module == "application" {
                (
                    self.worktree.clone(),
                    "com.example:multi-module-application-complete".to_owned(),
                )
            } else {
                (self.worktree.join("protocol"), format!("probe:{module}"))
            };
            let request = TestRequest {
                module: directory.join(module),
                selectors: selectors
                    .iter()
                    .map(|selector| selector.to_string())
                    .collect(),
                integration,
                java: self.java.clone(),
                debug_port: debug.then_some(0),
                platform: None,
            };
            let request = Request {
                worktree: self.worktree.clone().into(),
                directory,
                config: self.config.clone(),
                java: Default::default(),
                excluded_roots: vec![self.worktree.clone()],
                offline: true,
                profiles: Default::default(),
                operation: Operation::Tests {
                    request,
                    module: coordinate,
                },
            };
            let (cancel, cancelled) = async_channel::bounded(1);
            let (output, messages) = async_channel::bounded(256);
            let worker = async move {
                request
                    .execute(
                        self.environment.clone(),
                        &output,
                        &cancelled,
                        &self.executor,
                    )
                    .await
            };
            let mut port = None;
            let mut wrapper = false;
            let mut runner = false;
            let monitor = async {
                while let Ok(event) = messages.recv().await {
                    match event {
                        Output::ValidateTests(check) => {
                            check.try_send(Ok(())).context("Validation failed")?
                        }
                        Output::Launcher(name) => wrapper = name == "mvnw",
                        Output::Java(version) => runner = version.starts_with("17."),
                        Output::TestReady((_, actual)) => {
                            let bound = TcpListener::bind((Ipv4Addr::LOCALHOST, actual));
                            cancel.close();
                            ensure!(
                                bound.is_err_and(
                                    |error| error.kind() == std::io::ErrorKind::AddrInUse
                                ),
                                "JDWP reported readiness without an active loopback listener"
                            );
                            port = Some(actual);
                        }
                        _ => {}
                    }
                }
                Ok::<_, anyhow::Error>(())
            };
            // Drive the GPUI clock while waiting for the independent real JVM.
            let (result, received) = {
                let run = async { futures::join!(worker, monitor) }.fuse();
                futures::pin_mut!(run);
                let start = std::time::Instant::now();
                let interval = Duration::from_millis(150);
                loop {
                    futures::select_biased! {
                        done = run => break done,
                        _ = smol::unblock(move || std::thread::sleep(interval)).fuse() => {
                            self.executor.advance_clock(interval);
                            if start.elapsed() > Duration::from_secs(45) {
                                cancel.close();
                            }
                        }
                    }
                }
            };
            received?;
            if debug {
                let port = port.context("Missing JDWP listener announcement")?;
                ensure!(result.is_err_and(|err| err.to_string() == "Maven operation cancelled"));
                smol::unblock(move || {
                    for _ in 0..100 {
                        if TcpListener::bind((Ipv4Addr::LOCALHOST, port)).is_ok() {
                            return Ok(());
                        }
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    bail!("Cancelled fork kept the JDWP port open")
                })
                .await?;
                println!("{module} JDWP suspended on loopback, cancelled and port released");
                return Ok(None);
            }
            let Completion::Tests(report) = result? else {
                bail!("No test report")
            };
            ensure!(wrapper && runner, "Expected the Maven Wrapper on JDK 17");
            Ok(Some(report))
        }
    }

    #[gpui::test]
    #[ignore = "requires the isolated T09 Maven fixture, JDK 17 and JDK 21"]
    async fn isolated_java_test_runner(cx: &mut gpui::TestAppContext) {
        cx.executor().allow_parking();
        verify(cx.executor())
            .await
            .expect("isolated Java test runner");
    }

    async fn verify(executor: BackgroundExecutor) -> Result<()> {
        let fixture = Fixture::new(executor)?;
        for (module, selectors, integration, count, failures) in [
            (
                "application",
                vec!["com.example.multimodule.application.DemoApplicationTest#contextLoads"],
                false,
                1,
                0,
            ),
            (
                "negative",
                vec![
                    "junit4.FlakyFirstTimeTest#testErrorTestOne",
                    "junit4.FlakyFirstTimeTest#testFailingTestOne",
                ],
                false,
                2,
                2,
            ),
            (
                "ng",
                vec!["testng.CategoryCTest", "testng.BasicTest"],
                false,
                9,
                0,
            ),
            ("legacy", vec!["it.Surefire1490IT#test"], true, 1, 0),
            ("negative", vec!["jiras.surefire1152.FlakyIT"], true, 1, 1),
        ] {
            let report = fixture
                .run(module, &selectors, integration, false)
                .await?
                .context("No results")?;
            ensure!(
                report.success == (failures == 0) && report.cases.len() == count,
                "Unexpected {module} run ({} cases): {:?}",
                report.cases.len(),
                report.error
            );
            let failed = report
                .cases
                .iter()
                .filter(|case| {
                    matches!(case.status, TestStatus::Failed | TestStatus::Error)
                        && case.line.is_some()
                })
                .count();
            ensure!(failed == failures);
            println!("{module}: {count} selected cases, {failures} failures with source locations");
        }
        ensure!(
            !fixture
                .worktree
                .join("library/target/surefire-reports")
                .exists(),
            "Unselected upstream tests ran"
        );
        fixture
            .run("legacy", &["it.Surefire1490IT#test"], true, true)
            .await?;
        fixture
            .run("ng", &["testng.BasicTest"], false, true)
            .await?;
        Ok(())
    }
}
