use super::{TestCase, TestOutcome, TestReport, TestRequest, TestStatus, identifier, runner};
use crate::{java_runtime::JdkInstallation, maven::archive::Directory};
use anyhow::{Context as _, Result, bail, ensure};
use base64::Engine as _;
use sha2::{Digest as _, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    env, fs,
    io::Read as _,
    path::{Path, PathBuf},
    process::Command,
    sync::Arc,
};

const MAX_SELECTION: usize = 4096;
const MAX_REPORT: usize = 16 * 1024 * 1024;
const INVALID: &str = "Incomplete or unexpected JUnit execution plan";
const CHANGED: &str = "The JUnit runtime or test changed. Run the method again.";

/// IDs from the platform live for one result only. Never serialize them as task selectors.
#[derive(Clone, Eq, PartialEq)]
pub(crate) struct Retry {
    jdk: JdkInstallation,
    java: PathBuf,
    module: PathBuf,
    classpath: Arc<[PathBuf]>,
    launcher: Launcher,
    classes: BTreeMap<String, [u8; 32]>,
    targets: Vec<Target>,
}

impl std::fmt::Debug for Retry {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("JUnitRetry")
            .field("count", &self.targets.len())
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct Launcher {
    version: String,
    jdk: u32,
    digest: [u8; 32],
}

#[derive(Clone, Eq, PartialEq)]
struct Target {
    id: String,
    class: String,
    name: String,
}

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Method {
    class: String,
    name: String,
    invocation: Option<u32>,
}

struct Node {
    failure_type: Option<String>,
    id: String,
    duration_ms: u64,
    status: TestStatus,
    line: Option<u32>,
}

impl Node {
    fn matches_signature(&self, case: &TestCase) -> bool {
        let Some((_, reported)) = super::reported_signature(&case.name) else {
            return false;
        };
        let Some(reported) = reported else {
            // Some providers omit the types. Plan::parse already rejects two
            // overloads with the same method name and invocation number.
            return true;
        };
        let Some((_, suffix)) = self.id.split_once('(') else {
            return false;
        };
        let Some((types, _)) = suffix.split_once(')') else {
            return false;
        };
        let mut parameters = types.split(',');
        for name in reported.split(',').map(str::trim) {
            let Some(parameter) = parameters.next() else {
                return false;
            };
            let parameter = parameter.trim().replace("%5B%5D", "[]");
            if name != parameter && parameter.rsplit('.').next() != Some(name) {
                return false;
            }
        }
        parameters.next().is_none()
    }
}

struct Plan {
    launcher: Launcher,
    nodes: BTreeMap<Method, Node>,
}

fn ordinal(value: &str) -> Option<u32> {
    let index = value.parse::<u32>().ok()?;
    (index != 0 && index.to_string() == value).then_some(index)
}

impl Method {
    fn from_case(case: &TestCase) -> Option<Self> {
        let name = case.method()?;
        let invocation = if case.name.ends_with(']') {
            let (_, index) = case.name.strip_suffix(']')?.rsplit_once('[')?;
            Some(ordinal(index)?)
        } else {
            None
        };
        Some(Self {
            class: case.class.clone(),
            name: name.into(),
            invocation,
        })
    }

    fn from_platform(class: &str, name: &str, id: &str) -> Option<Self> {
        if class.len() > 1024
            || !class.split('.').all(identifier)
            || !identifier(name)
            || name.len() > 512
            || id.len() > 2048
        {
            return None;
        }
        // Parse the IDs we actually support. In particular, do not execute a
        // container, a dynamic factory or a different engine as a fallback.
        let prefix = format!("[engine:junit-jupiter]/[class:{class}]/[");
        let tail = id.strip_prefix(&prefix)?;
        let (signature, invocation) = if let Some(tail) = tail.strip_prefix("test-template:") {
            let (signature, index) = tail.split_once("]/[test-template-invocation:#")?;
            (signature, Some(ordinal(index.strip_suffix(']')?)?))
        } else {
            (tail.strip_prefix("method:")?.strip_suffix(']')?, None)
        };
        let types = signature
            .strip_prefix(name)?
            .strip_prefix('(')?
            .strip_suffix(')')?;
        if !types.is_empty()
            && !types.split(',').all(|kind| {
                kind.trim()
                    .trim_end_matches("%5B%5D")
                    .split('.')
                    .all(identifier)
            })
        {
            return None;
        }
        Some(Self {
            class: class.into(),
            name: name.into(),
            invocation,
        })
    }
}

impl Plan {
    fn parse(contents: &str) -> Result<Self> {
        ensure!(
            contents.len() <= MAX_REPORT && contents.ends_with('\n'),
            INVALID
        );
        let mut lines = contents.lines();
        let mut header = lines.next().context(INVALID)?.split('\t');
        ensure!(header.next() == Some("LUMA-JUNIT-2"), INVALID);
        let version = header.next().context(INVALID)?;
        ensure!(
            version.len() <= 32
                && version.split('.').count() == 3
                && (version.starts_with("1.") || version.starts_with("6."))
                && version
                    .split('.')
                    .all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit())),
            INVALID
        );
        let jdk = header.next().context(INVALID)?;
        let jdk = if jdk == "1.8" {
            8
        } else {
            jdk.parse::<u32>().ok().context(INVALID)?
        };
        let digest = base64::engine::general_purpose::STANDARD
            .decode(header.next().context(INVALID)?)
            .ok()
            .and_then(|bytes| bytes.try_into().ok())
            .context(INVALID)?;
        ensure!(header.next().is_none() && jdk >= 8, INVALID);
        let launcher = Launcher {
            version: version.into(),
            jdk,
            digest,
        };
        let count = lines
            .next_back()
            .and_then(|line| line.strip_prefix("end\t"))
            .and_then(|count| count.parse::<usize>().ok())
            .context(INVALID)?;
        ensure!(count <= super::MAX_CASES, INVALID);
        let mut nodes = BTreeMap::new();
        for row in lines {
            ensure!(nodes.len() < count && row.len() <= 8192, INVALID);
            let mut columns = row.split('\t');
            let class = columns.next().context(INVALID)?;
            let name = columns.next().context(INVALID)?;
            let id = columns.next().context(INVALID)?;
            let key = Method::from_platform(class, name, id).context(INVALID)?;
            let status = match columns.next() {
                Some("passed") => TestStatus::Passed,
                Some("skipped") => TestStatus::Skipped,
                Some("failed") => TestStatus::Failed,
                Some("error") => TestStatus::Error,
                _ => bail!(INVALID),
            };
            let duration_ms = columns
                .next()
                .and_then(|v| v.parse::<u64>().ok())
                .context(INVALID)?;
            let line = columns
                .next()
                .and_then(|v| v.parse::<u32>().ok())
                .context(INVALID)?;
            let failure_type = columns.next().context(INVALID)?;
            ensure!(
                columns.next().is_none()
                    && duration_ms <= 3_600_000
                    && (failure_type.is_empty()
                        || (matches!(status, TestStatus::Failed | TestStatus::Error)
                            && failure_type.len() <= 512
                            && failure_type.split('.').all(identifier))),
                INVALID
            );
            let node = Node {
                failure_type: (!failure_type.is_empty()).then(|| failure_type.to_owned()),
                id: id.into(),
                status,
                duration_ms,
                line: (line > 0).then_some(line),
            };
            ensure!(nodes.insert(key, node).is_none(), INVALID);
        }
        ensure!(count == nodes.len(), INVALID);
        Ok(Self { launcher, nodes })
    }

    fn read(directory: &Path) -> Result<Self> {
        let directory = Directory::root(directory)?.context(INVALID)?;
        let files = directory
            .matching_names(64, |name| {
                name.starts_with("plan-") && name.ends_with(".tsv")
            })?
            .context(INVALID)?;
        let mut remaining = MAX_REPORT;
        let mut result: Option<Self> = None;
        for name in files {
            let file = directory.regular_file(&name)?.context(INVALID)?;
            let mut contents = String::new();
            file.take(remaining as u64 + 1)
                .read_to_string(&mut contents)?;
            remaining = remaining.checked_sub(contents.len()).context(INVALID)?;
            let part = Self::parse(&contents)?;
            if let Some(plan) = &mut result {
                ensure!(
                    plan.launcher == part.launcher
                        && plan.nodes.len() + part.nodes.len() <= super::MAX_CASES,
                    INVALID
                );
                for (key, node) in part.nodes {
                    ensure!(plan.nodes.insert(key, node).is_none(), INVALID);
                }
            } else {
                result = Some(part);
            }
        }
        result.context(INVALID)
    }

    fn failures(&self, cases: &[TestCase]) -> Option<Vec<Target>> {
        if self.nodes.len() != cases.len() {
            return None;
        }
        let mut seen = BTreeSet::new();
        let mut failed = Vec::new();
        let mut parameterized = false;
        for case in cases {
            let key = Method::from_case(case)?;
            let node = self.nodes.get(&key)?;
            if node.status != case.status
                || !node.matches_signature(case)
                || !seen.insert(key.clone())
            {
                return None;
            }
            if matches!(node.status, TestStatus::Failed | TestStatus::Error) {
                parameterized |= key.invocation.is_some();
                failed.push(Target {
                    id: node.id.clone(),
                    class: case.class.clone(),
                    name: case.name.clone(),
                });
            }
        }
        (parameterized
            && failed.len() <= MAX_SELECTION
            && failed
                .iter()
                .map(|target| target.id.len() + 1)
                .sum::<usize>()
                <= 4 * 1024 * 1024)
            .then_some(failed)
    }

    fn selected(mut self, targets: &[Target]) -> Result<Vec<TestCase>> {
        ensure!(
            !targets.is_empty() && targets.len() == self.nodes.len(),
            INVALID
        );
        let mut cases = Vec::with_capacity(targets.len());
        for target in targets {
            let mut case = TestCase {
                class: target.class.clone(),
                name: target.name.clone(),
                duration_ms: 0,
                status: TestStatus::Skipped,
                line: None,
                message: None,
            };
            let node = self
                .nodes
                .remove(&Method::from_case(&case).context(INVALID)?)
                .context(INVALID)?;
            ensure!(
                node.id == target.id && node.matches_signature(&case),
                INVALID
            );
            case.message = node.failure_type;
            case.status = node.status;
            case.duration_ms = node.duration_ms;
            case.line = node.line;
            cases.push(case);
        }
        ensure!(self.nodes.is_empty(), INVALID);
        Ok(cases)
    }
}

#[derive(Clone)]
pub(crate) struct Platform {
    pub classpath: Arc<[PathBuf]>,
    pub repository: Option<PathBuf>,
    pub retry: Option<Retry>,
    pub cache: AdapterCache,
}

#[derive(Default, Clone)]
pub(crate) struct AdapterCache(Arc<parking_lot::Mutex<Option<Arc<Adapter>>>>);

struct Adapter {
    jdk: JdkInstallation,
    listener: Vec<u8>,
    launcher: Vec<u8>,
}

impl AdapterCache {
    fn get(&self, jdk: &JdkInstallation) -> Option<Arc<Adapter>> {
        self.0
            .lock()
            .as_ref()
            .filter(|adapter| adapter.jdk == *jdk)
            .cloned()
    }

    fn store(&self, directory: &Path, jdk: &JdkInstallation) -> Result<Arc<Adapter>> {
        // Read only the two IDE classes, before any project code sees this directory.
        let adapter = Arc::new(Adapter {
            jdk: jdk.clone(),
            listener: class_bytes(directory, "dev.luma.junit.LumaTestListener", 64 * 1024)?,
            launcher: class_bytes(directory, "dev.luma.junit.LumaTestLauncher", 64 * 1024)?,
        });
        *self.0.lock() = Some(adapter.clone());
        Ok(adapter)
    }
}

pub(crate) struct Bridge {
    directory: tempfile::TempDir,
    jdk: JdkInstallation,
}

fn digest(path: &Path, limit: usize) -> Result<[u8; 32]> {
    let parent = Directory::root(path.parent().context(CHANGED)?)?.context(CHANGED)?;
    let file = parent
        .regular_file(
            path.file_name()
                .and_then(|name| name.to_str())
                .context(CHANGED)?,
        )?
        .context(CHANGED)?;
    let mut bytes = Vec::new();
    file.take(limit as u64 + 1).read_to_end(&mut bytes)?;
    ensure!(!bytes.is_empty() && bytes.len() <= limit, CHANGED);
    Ok(Sha256::digest(&bytes).into())
}

impl Launcher {
    fn local_jar(&self, repository: &Path, roots: &[PathBuf]) -> Result<PathBuf> {
        let repository = repository.canonicalize().context(CHANGED)?;
        let repository = util::paths::SanitizedPath::new(&repository).as_path();
        ensure!(
            !roots.iter().any(|root| repository.starts_with(root)),
            CHANGED
        );
        // The report carries a version and digest, never a path or a command.
        let jar = repository
            .join("org/junit/platform/junit-platform-launcher")
            .join(&self.version)
            .join(format!("junit-platform-launcher-{}.jar", self.version));
        ensure!(digest(&jar, 8 * 1024 * 1024)? == self.digest, CHANGED);
        Ok(jar)
    }
}

impl Retry {
    pub(crate) fn len(&self) -> usize {
        self.targets.len()
    }

    fn matches_selectors(&self, selectors: &[String]) -> bool {
        let methods = self
            .targets
            .iter()
            .filter_map(|target| {
                Some(format!(
                    "{}#{}",
                    target.class,
                    super::reported_method(&target.name)?
                ))
            })
            .collect::<BTreeSet<_>>();
        !methods.is_empty()
            && methods.len() == selectors.len()
            && methods.iter().eq(selectors.iter().collect::<BTreeSet<_>>())
    }

    fn verify(&self, request: &TestRequest, roots: &[PathBuf]) -> Result<PathBuf> {
        let platform = request.platform.as_ref().context(CHANGED)?;
        ensure!(
            self.java == request.java
                && self.module == request.module
                && platform.classpath == self.classpath
                && request.debug_port.is_none()
                && !request.integration
                && self.matches_selectors(&request.selectors),
            CHANGED
        );
        let jar = self
            .launcher
            .local_jar(platform.repository.as_deref().context(CHANGED)?, roots)?;
        let output = self.module.join("target/test-classes");
        ensure!(platform.classpath.contains(&output), CHANGED);
        for (class, expected) in &self.classes {
            ensure!(&test_class_digest(&output, class)? == expected, CHANGED);
        }
        Ok(jar)
    }

    fn remaining(&self, cases: &[TestCase]) -> Option<Self> {
        let targets = self
            .targets
            .iter()
            .zip(cases)
            .filter(|(_, case)| matches!(case.status, TestStatus::Failed | TestStatus::Error))
            .map(|(target, _)| target.clone())
            .collect::<Vec<_>>();
        if targets.is_empty() {
            return None;
        }
        let mut retry = self.clone();
        retry
            .classes
            .retain(|class, _| targets.iter().any(|target| &target.class == class));
        retry.targets = targets;
        Some(retry)
    }
}

fn test_class_digest(output: &Path, class: &str) -> Result<[u8; 32]> {
    let bytes = class_bytes(output, class, crate::java_project::binary::MAX_CLASS)?;
    Ok(Sha256::digest(bytes).into())
}

fn class_bytes(output: &Path, class: &str, limit: usize) -> Result<Vec<u8>> {
    use crate::java_project::binary;
    ensure!(class.split('.').all(identifier), CHANGED);
    let internal = class.replace('.', "/");
    let path = output.join(format!("{internal}.class"));
    let directory = Directory::root(path.parent().context(CHANGED)?)?.context(CHANGED)?;
    let file = directory
        .regular_file(
            path.file_name()
                .and_then(|name| name.to_str())
                .context(CHANGED)?,
        )?
        .context(CHANGED)?;
    let mut bytes = Vec::new();
    file.take(limit as u64 + 1).read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= limit, CHANGED);
    binary::verify_name(&bytes, &internal).context(CHANGED)?;
    Ok(bytes)
}

impl Bridge {
    pub(crate) fn directory(&self) -> &Path {
        self.directory.path()
    }

    pub(crate) async fn prepare<F: Future<Output = Result<()>>>(
        request: &TestRequest,
        roots: &[PathBuf],
        compile: impl FnOnce(Command) -> F,
    ) -> Result<Self> {
        use crate::debugger::java::tools;
        let platform = request.platform.as_ref().context(CHANGED)?;
        let home = request.java.ancestors().nth(2).context(CHANGED)?;
        let jdk = crate::java_runtime::inspect_jdk(home, roots)?;
        ensure!(
            platform.retry.as_ref().is_none_or(|retry| retry.jdk == jdk),
            CHANGED
        );
        let compiler = jdk
            .home
            .join(format!("bin/javac{}", env::consts::EXE_SUFFIX));
        ensure!(
            compiler.is_file() && compiler.canonicalize()?.starts_with(&jdk.home),
            CHANGED
        );
        let jars = tools::bundles(roots)?
            .into_iter()
            .map(PathBuf::from)
            .filter(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| {
                        [
                            "junit-platform-launcher_1.",
                            "junit-platform-engine_1.",
                            "junit-platform-commons_1.",
                            "org.opentest4j_",
                            "org.apiguardian.api_",
                        ]
                        .iter()
                        .any(|prefix| name.starts_with(prefix))
                    })
            })
            .collect::<Vec<_>>();
        ensure!(jars.len() == 5, CHANGED);
        let mut builder = tempfile::Builder::new();
        builder.prefix("luma-junit-");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            builder.permissions(fs::Permissions::from_mode(0o700));
        }
        let directory = builder.tempdir()?;
        let root = directory.path();
        let actual = root.canonicalize()?;
        ensure!(
            !roots
                .iter()
                .any(|tree| actual.starts_with(tree) || root.starts_with(tree)),
            CHANGED
        );
        let value = root.to_str().context(CHANGED)?;
        ensure!(
            !value.contains([',', '*', '?']) && runner::configured_path(value)? == root,
            CHANGED
        );
        let adapter = if let Some(adapter) = platform.cache.get(&jdk) {
            adapter
        } else {
            let staging = builder.tempdir_in(root)?;
            let root = staging.path();
            fs::write(
                root.join("LumaTestListener.java"),
                include_str!("../../debugger/java/junit/LumaTestListener.java"),
            )?;
            let mut command = util::command::new_std_command(compiler);
            command.env_clear().current_dir(root);
            for key in ["SystemRoot", "WINDIR"] {
                if let Some(value) = env::var_os(key) {
                    command.env(key, value);
                }
            }
            command
                .env("JAVA_HOME", &jdk.home)
                .env("HOME", root)
                .env("TMPDIR", root)
                .env("TEMP", root)
                .args([
                    "-J-Djava.awt.headless=true",
                    "-J-XX:-UsePerfData",
                    "-proc:none",
                    "-encoding",
                    "UTF-8",
                    "-classpath",
                ])
                .arg(env::join_paths(jars)?)
                .args(["-d", ".", "LumaTestListener.java"]);
            fs::write(
                root.join("LumaTestLauncher.java"),
                include_str!("../../debugger/java/junit/LumaTestLauncher.java"),
            )?;
            command.arg("LumaTestLauncher.java");
            compile(command).await?;
            let adapter = platform.cache.store(root, &jdk)?;
            staging.close()?;
            adapter
        };
        let package = root.join("dev/luma/junit");
        fs::create_dir_all(&package)?;
        fs::write(package.join("LumaTestListener.class"), &adapter.listener)?;
        if platform.retry.is_some() {
            fs::write(package.join("LumaTestLauncher.class"), &adapter.launcher)?;
        } else {
            let services = root.join("META-INF/services");
            fs::create_dir_all(&services)?;
            fs::write(
                services.join("org.junit.platform.launcher.TestExecutionListener"),
                "dev.luma.junit.LumaTestListener\n",
            )?;
        }
        Ok(Self { directory, jdk })
    }

    pub(crate) fn observe(
        &self,
        request: &TestRequest,
        report: &TestReport,
        roots: &[PathBuf],
    ) -> Result<Option<Retry>> {
        let platform = request.platform.as_ref().context(CHANGED)?;
        let plan = Plan::read(self.directory())?;
        let Some(targets) = plan.failures(&report.cases) else {
            return Ok(None);
        };
        ensure!(self.jdk.major == plan.launcher.jdk, CHANGED);
        plan.launcher
            .local_jar(platform.repository.as_deref().context(CHANGED)?, roots)?;
        let output = request.module.join("target/test-classes");
        let mut classes = BTreeMap::new();
        for target in &targets {
            if !classes.contains_key(&target.class) {
                classes.insert(
                    target.class.clone(),
                    test_class_digest(&output, &target.class)?,
                );
            }
        }
        Ok(Some(Retry {
            jdk: self.jdk.clone(),
            java: request.java.clone(),
            module: request.module.clone(),
            classpath: platform.classpath.clone(),
            launcher: plan.launcher,
            classes,
            targets,
        }))
    }

    pub(crate) fn launch(&self, request: &TestRequest, roots: &[PathBuf]) -> Result<Command> {
        let platform = request.platform.as_ref().context(CHANGED)?;
        let retry = platform.retry.as_ref().context(CHANGED)?;
        ensure!(
            self.jdk == retry.jdk && self.jdk.major == retry.launcher.jdk,
            CHANGED
        );
        let launcher = retry.verify(request, roots)?;
        // Put the verified module output ahead of any dependency containing
        // another copy of this class. All remaining entries come from JDT.
        let output = request.module.join("target/test-classes");
        let classpath = env::join_paths(
            [self.directory(), &output, &launcher].into_iter().chain(
                platform
                    .classpath
                    .iter()
                    .map(PathBuf::as_path)
                    .filter(|path| *path != output && *path != launcher),
            ),
        )?;
        let selection = self.directory().join("selection.txt");
        let ids = retry
            .targets
            .iter()
            .map(|target| target.id.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        fs::write(&selection, ids)?;
        let mut command = util::command::new_std_command(&request.java);
        command
            .current_dir(&request.module)
            .arg("-cp")
            .arg(classpath)
            .arg("dev.luma.junit.LumaTestLauncher")
            .arg(selection);
        Ok(command)
    }

    pub(crate) fn selected_report(&self, request: &TestRequest) -> Result<TestReport> {
        let retry = request.retry().context(CHANGED)?;
        let plan = Plan::read(self.directory())?;
        ensure!(plan.launcher == retry.launcher, CHANGED);
        let cases = plan.selected(&retry.targets)?;
        let failed = retry.remaining(&cases);
        let (outcome, error) = if failed.is_some() {
            (TestOutcome::Failed, None)
        } else if cases.iter().all(|case| case.status == TestStatus::Skipped) {
            (TestOutcome::AllSkipped, Some("All tests skipped".into()))
        } else if cases.iter().any(|case| case.status == TestStatus::Skipped) {
            (TestOutcome::MissingReport, Some(INVALID.into()))
        } else {
            (TestOutcome::Passed, None)
        };
        Ok(TestReport {
            success: outcome == TestOutcome::Passed,
            cases,
            error,
            outcome,
            retry: failed,
            complete: true,
            invocation_run: true,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CLASS: &str = "app.InvoiceTest";
    const ID: &str = "[engine:junit-jupiter]/[class:app.InvoiceTest]/[test-template:submit(int)]/[test-template-invocation:#2]";

    fn plan(rows: &[(&str, &str)]) -> String {
        let digest = base64::engine::general_purpose::STANDARD.encode([1u8; 32]);
        let mut output = format!("LUMA-JUNIT-2\t1.3.1\t17\t{digest}\n");
        for (id, status) in rows {
            output.push_str(&format!("{CLASS}\tsubmit\t{id}\t{status}\t14\t47\t\n"));
        }
        output.push_str(&format!("end\t{}\n", rows.len()));
        output
    }

    fn case(name: &str, status: TestStatus) -> TestCase {
        TestCase {
            class: CLASS.into(),
            name: name.into(),
            duration_ms: 18,
            status,
            message: None,
            line: None,
        }
    }

    #[test]
    fn retry_requires_a_bijection_with_the_current_surefire_report() -> Result<()> {
        let first = ID.replace("#2", "#1");
        let third = ID.replace("#2", "#3");
        let contents = plan(&[(ID, "failed"), (&third, "passed"), (&first, "passed")]);
        let current = Plan::parse(&contents)?;
        let mut cases = [
            case("submit{int}[1]", TestStatus::Passed),
            case("submit(int)[2]", TestStatus::Failed),
            case("submit{int}[3]", TestStatus::Passed),
        ];
        let targets = current.failures(&cases).context("Expected one retry")?;
        let [target] = targets.as_slice() else {
            bail!("Unexpected retry count");
        };
        assert_eq!(target.id, ID);
        assert_eq!(target.name, "submit(int)[2]");
        assert!(current.failures(&cases[1..]).is_none());
        cases[1].status = TestStatus::Passed;
        assert!(current.failures(&cases).is_none());
        cases[1].status = TestStatus::Failed;
        for name in [
            "submit{String}[2]",
            "submit{long}[2]",
            "submit{int,int}[2]",
            "submit[0]",
            "submit[02]",
            "submit [2]",
            "submit[amount=42]",
            "submit[1]",
            "invoice",
        ] {
            cases[1].name = name.into();
            assert!(current.failures(&cases).is_none(), "{name}");
        }
        let one = Plan::parse(&plan(&[(ID, "passed")]))?.selected(&targets)?;
        let [result] = one.as_slice() else {
            bail!("Expected a single test result");
        };
        assert_eq!(result.name, "submit(int)[2]");
        assert_eq!(result.duration_ms, 14);
        assert_eq!(result.line, Some(47));
        assert_eq!(result.status, TestStatus::Passed);
        assert!(Plan::parse(&contents)?.selected(&targets).is_err());
        assert!(
            Plan::parse(&plan(&[(&first, "passed")]))?
                .selected(&targets)
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn invalid_or_incomplete_junit_events_never_satisfy_a_selection() {
        let recorded = plan(&[(ID, "failed")]);
        for bad in [
            recorded.replace("junit-jupiter", "junit-vintage"),
            recorded.replace("class:app.", "class:other."),
            recorded.replace("submit(int)", "submitOrder(int)"),
            recorded.replace("test-template:", "test-factory:"),
            recorded.replace("#2", "#0"),
            recorded.replace("#2", "#-1"),
            recorded.replace("#2", "#02"),
            recorded.replace("1.3.1", "1.3.1/other"),
            recorded.replace("1.3.1", "9.2.1"),
            recorded.replace("failed", "unknown"),
            recorded.replace("end\t1\n", ""),
            recorded.replace("end\t1\n", "end\t2\n"),
            recorded.trim_end().to_string(),
            plan(&[(ID, "failed"), (ID, "passed")]),
        ] {
            assert!(Plan::parse(&bad).is_err());
        }
    }

    #[test]
    fn plans_from_distinct_forks_must_agree_and_must_not_reuse_an_id() -> Result<()> {
        let scratch = tempfile::tempdir()?;
        let root = scratch.path();
        let original = plan(&[(ID, "failed")]);
        let other = original.replace("#2", "#1");
        fs::write(root.join("plan-first.tsv"), &original)?;
        fs::write(root.join("plan-second.tsv"), &other)?;
        assert_eq!(Plan::read(root)?.nodes.len(), 2);
        fs::write(
            root.join("plan-second.tsv"),
            other.replace("\t17\t", "\t21\t"),
        )?;
        assert!(Plan::read(root).is_err());
        fs::write(root.join("plan-second.tsv"), &original)?;
        assert!(Plan::read(root).is_err());
        Ok(())
    }

    fn installation(root: &Path) -> JdkInstallation {
        JdkInstallation {
            home: root.join("jdk"),
            major: 17,
            version: "17.0.17".into(),
            vendor: "Test".into(),
            architecture: "x86_64".into(),
            source: crate::java_runtime::JdkSource::Configured,
            os: None,
        }
    }

    #[test]
    fn multiple_failures_retry_only_the_remaining_ids_and_never_certify_a_skipped_invocation()
    -> Result<()> {
        let folder = tempfile::tempdir()?;
        let root = folder.path();
        let first = ID.replace("#2", "#1");
        let plan_text = plan(&[(ID, "failed"), (&first, "failed")]);
        let initial = Plan::parse(&plan_text)?;
        let cases = [
            case("submit{int}[1]", TestStatus::Failed),
            case("submit{int}[2]", TestStatus::Failed),
        ];
        let targets = initial.failures(&cases).context("Both failures")?;
        let module = root.join("library");
        let jdk = installation(root);
        let java = jdk.home.join("bin/java");
        let classpath: Arc<[PathBuf]> = vec![module.join("target/test-classes")].into();
        let retry = Retry {
            java: java.clone(),
            jdk: jdk.clone(),
            module: module.clone(),
            classpath: classpath.clone(),
            launcher: initial.launcher,
            classes: BTreeMap::from([(CLASS.into(), [4; 32])]),
            targets,
        };
        assert!(retry.matches_selectors(&[format!("{CLASS}#submit")]));
        assert!(!retry.matches_selectors(&[format!("{CLASS}#submit"), format!("{CLASS}#submit")]));
        assert!(!retry.matches_selectors(&[format!("{CLASS}#other")]));
        let request = TestRequest {
            java,
            module,
            selectors: vec![format!("{CLASS}#submit")],
            integration: false,
            debug_port: None,
            platform: Some(Platform {
                classpath,
                repository: None,
                retry: Some(retry),
                cache: AdapterCache::default(),
            }),
        };
        assert_eq!(request.goals(), &["test-compile"]);
        let bridge = Bridge {
            directory: tempfile::tempdir_in(root)?,
            jdk,
        };
        let path = bridge.directory().join("plan-1.tsv");
        fs::write(&path, plan(&[(ID, "failed"), (&first, "passed")]))?;
        let report = bridge.selected_report(&request)?;
        ensure!(
            report.is_invocation_run()
                && !report.success
                && report.outcome() == TestOutcome::Failed
        );
        let targets = &report.retry.as_ref().context("Remaining failure")?.targets;
        ensure!(targets.len() == 1 && targets.first().is_some_and(|target| target.id == ID));
        fs::write(&path, plan(&[(ID, "passed"), (&first, "skipped")]))?;
        let partial = bridge.selected_report(&request)?;
        assert!(!partial.success && partial.outcome() == TestOutcome::MissingReport);
        fs::write(&path, plan(&[(ID, "skipped"), (&first, "skipped")]))?;
        let skipped = bridge.selected_report(&request)?;
        assert!(!skipped.success && skipped.outcome() == TestOutcome::AllSkipped);
        fs::write(&path, plan(&[(ID, "passed")]))?;
        assert!(bridge.selected_report(&request).is_err());
        fs::write(&path, plan_text.replace("1.3.1", "1.8.2"))?;
        assert!(bridge.selected_report(&request).is_err());
        Ok(())
    }

    #[test]
    fn launcher_artifacts_must_match_the_original_content_outside_the_reactor() -> Result<()> {
        let folder = tempfile::tempdir()?;
        let root = folder.path().canonicalize()?;
        let repository = root.join("repository");
        let jar = repository.join(
            "org/junit/platform/junit-platform-launcher/1.3.1/junit-platform-launcher-1.3.1.jar",
        );
        fs::create_dir_all(jar.parent().context("Launcher directory")?)?;
        fs::write(&jar, b"fixture")?;
        let launcher = Launcher {
            version: "1.3.1".into(),
            jdk: 17,
            digest: Sha256::digest(b"fixture").into(),
        };
        assert!(launcher.local_jar(&repository, &[]).is_ok());
        assert!(
            launcher
                .local_jar(&repository, std::slice::from_ref(&root))
                .is_err()
        );
        fs::write(&jar, b"changed")?;
        assert!(launcher.local_jar(&repository, &[]).is_err());
        #[cfg(unix)]
        {
            fs::write(&jar, b"fixture")?;
            fs::hard_link(&jar, root.join("duplicate.jar"))?;
            assert!(launcher.local_jar(&repository, &[]).is_err());
        }
        Ok(())
    }

    #[test]
    fn adapter_cache_is_per_project_and_jdk_and_rejects_invalid_compiler_output() -> Result<()> {
        let folder = tempfile::tempdir()?;
        let root = folder.path();
        let mut jdk = installation(root);
        let cache = AdapterCache::default();
        let second_run = cache.clone();
        let previous = Arc::new(Adapter {
            jdk: jdk.clone(),
            listener: vec![1],
            launcher: vec![2],
        });
        *cache.0.lock() = Some(previous.clone());
        assert!(AdapterCache::default().get(&jdk).is_none());
        assert!(
            second_run
                .get(&jdk)
                .is_some_and(|cached| Arc::ptr_eq(&cached, &previous))
        );
        jdk.version = "17.0.18".into();
        assert!(cache.get(&jdk).is_none());
        jdk.home = root.join("another");
        let package = root.join("dev/luma/junit");
        fs::create_dir_all(&package)?;
        fs::write(
            package.join("LumaTestListener.class"),
            b"missing class header",
        )?;
        assert!(cache.store(root, &jdk).is_err());
        assert!(cache.get(&jdk).is_none());
        assert!(cache.get(&previous.jdk).is_some());
        Ok(())
    }

    #[test]
    fn primitive_and_array_signatures_are_checked_even_when_the_report_uses_simple_names()
    -> Result<()> {
        let id = ID.replace("submit(int)", "submit(java.lang.String%5B%5D, int)");
        let text = plan(&[(&id, "failed")]);
        let current = Plan::parse(&text)?;
        for valid in [
            "submit(String[], int)[2]",
            "submit{java.lang.String[],int}[2]",
        ] {
            assert!(
                current
                    .failures(&[case(valid, TestStatus::Failed)])
                    .is_some(),
                "{valid}"
            );
        }
        for invalid in [
            "submit(String,int)[2]",
            "submit(String[],long)[2]",
            "submit(other.String[],int)[2]",
        ] {
            assert!(
                current
                    .failures(&[case(invalid, TestStatus::Failed)])
                    .is_none(),
                "{invalid}"
            );
        }
        assert!(Plan::parse(&text.replace("\t47\t\n", "\t47\tfile:///private\n")).is_err());
        Ok(())
    }
}
