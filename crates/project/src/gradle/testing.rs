use super::*;
use crate::{
    WorktreeSettings,
    java_project::source::read_document,
    maven::test_run::{TestCase, TestOutcome, TestStatus},
};
use settings::Settings as _;
use sha2::{Digest as _, Sha256};
use std::{
    fs,
    io::{Read as _, Write as _},
};

const MAX_CASES: usize = 4096;
const MAX_REPORT: u64 = 4 * 1024 * 1024;

fn unavailable() -> &'static str {
    i18n::t("Gradle test selection is ambiguous or unavailable.")
}

fn changed() -> &'static str {
    i18n::t("Gradle test target changed. Refresh and choose it again.")
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TestTask {
    pub task: String,
    pub source_set: String,
}

impl TestTask {
    pub fn module(&self) -> Option<&str> {
        task_owner(&self.task)
    }

    fn source<'a>(&self, model: &'a GradleProject) -> Result<&'a SourceSet> {
        let module = self
            .module()
            .and_then(|path| model.module(path))
            .context(unavailable())?;
        ensure!(
            model.has_task(&self.task) && segment(&self.source_set) && self.source_set != "main",
            "{}",
            unavailable()
        );
        let build = model.build_directory(module).context(unavailable())?;
        let source = module
            .source_sets
            .iter()
            .find(|set| set.name == self.source_set)
            .context(unavailable())?;
        ensure!(
            !source.java.is_empty()
                && !source.classes.is_empty()
                && source
                    .java
                    .iter()
                    .all(|path| path.starts_with(&module.directory))
                && source.classes.iter().all(|path| path.starts_with(build)),
            "{}",
            unavailable()
        );
        Ok(source)
    }
}

impl GradleProject {
    pub(super) fn check_test_tasks(&self) -> Result<()> {
        let mut tasks = BTreeSet::new();
        for task in &self.test_tasks {
            ensure!(tasks.insert(&task.task), "{}", unavailable());
            task.source(self)?;
        }
        Ok(())
    }
}

#[derive(Debug)]
struct TestClass {
    path: PathBuf,
    name: String,
    digest: [u8; 32],
    methods: BTreeMap<String, Option<u32>>,
    lines: u32,
}

fn java_name(name: &str) -> bool {
    name.len() <= 256
        && name.starts_with(|ch: char| ch.is_alphabetic() || matches!(ch, '_' | '$'))
        && name
            .chars()
            .all(|ch| ch.is_alphanumeric() || matches!(ch, '_' | '$'))
}

impl TestClass {
    fn parse(path: PathBuf, source: &str) -> Option<Self> {
        let declarations = language::declarations(source, None, &path).ok()?;
        let mut classes = declarations.iter().filter(|item| {
            item.kind == language::SymbolKind::Class
                && path.file_stem().and_then(|name| name.to_str()) == Some(&item.name)
        });
        let class = classes.next()?;
        if classes.next().is_some() {
            return None;
        }
        let owner = if class.container.is_empty() {
            class.name.clone()
        } else {
            format!("{}::{}", class.container, class.name)
        };
        let name = owner.replace("::", ".");
        if name.len() > 512 || !name.split('.').all(java_name) {
            return None;
        }
        let mut methods = BTreeMap::new();
        for item in &declarations {
            if item.kind == language::SymbolKind::Method
                && item.container == owner
                && java_name(&item.name)
            {
                let line = source
                    .get(..item.range.start)?
                    .bytes()
                    .filter(|byte| *byte == b'\n')
                    .count() as u32
                    + 1;
                // Gradle's method selector cannot disambiguate overloaded declarations.
                methods
                    .entry(item.name.clone())
                    .and_modify(|line| *line = None)
                    .or_insert(Some(line));
            }
        }
        if methods.is_empty() {
            return None;
        }
        Some(Self {
            path,
            name,
            methods,
            digest: Sha256::digest(source).into(),
            lines: source.lines().count() as u32,
        })
    }
}

#[derive(Clone, Debug)]
pub struct GradleTestTarget {
    model: Arc<GradleProject>,
    task: TestTask,
    class: Arc<TestClass>,
    method: Option<String>,
}

impl GradleTestTarget {
    pub fn task(&self) -> &TestTask {
        &self.task
    }
    pub fn class(&self) -> &str {
        &self.class.name
    }
    pub fn method(&self) -> Option<&str> {
        self.method.as_deref()
    }
    pub fn path(&self) -> &Path {
        &self.class.path
    }
    pub fn belongs_to(&self, model: &Arc<GradleProject>) -> bool {
        Arc::ptr_eq(&self.model, model)
    }
    pub fn selector(&self) -> String {
        match self.method() {
            Some(method) => format!("{}.{method}", self.class()),
            None => self.class().to_owned(),
        }
    }

    fn select(&self, method: &str) -> Option<Self> {
        if self.method().is_some_and(|name| name != method)
            || self.class.methods.get(method)?.is_none()
        {
            return None;
        }
        Some(Self {
            method: Some(method.to_owned()),
            ..self.clone()
        })
    }

    fn validate(&self, project: &Project, cx: &mut App) -> Result<Scope> {
        let scope = test_scope(project, &self.model, &self.task, cx)?;
        ensure!(
            visible(project, &scope, self.path(), cx)
                && self
                    .method()
                    .is_none_or(|method| self.select(method).is_some()),
            "{}",
            changed()
        );
        Ok(scope)
    }
}

#[derive(Debug)]
pub struct GradleTestReport {
    pub target: GradleTestTarget,
    pub outcome: TestOutcome,
    pub cases: Vec<TestCase>,
    revision: u64,
}

impl GradleTestReport {
    pub fn current(&self, project: &Project, cx: &App) -> bool {
        project.gradle_is_current(&self.target.model, cx)
            && self.revision == project.java_source_revision(self.target.model.tree)
    }

    pub fn retry(&self, index: usize) -> Option<GradleTestTarget> {
        let case = self.cases.get(index)?;
        if case.class != self.target.class()
            || !matches!(case.status, TestStatus::Failed | TestStatus::Error)
        {
            return None;
        }
        self.target.select(&case.name)
    }
}

fn test_scope(
    project: &Project,
    model: &Arc<GradleProject>,
    task: &TestTask,
    cx: &mut App,
) -> Result<Scope> {
    let scope = Scope::new(project, &model.root, cx)?;
    ensure!(
        project.gradle_is_current(model, cx)
            && model.tree == scope.tree
            && model.test_tasks.contains(task),
        "{}",
        changed()
    );
    ensure!(
        !project.opened_buffers(cx).iter().any(|handle| {
            let buffer = handle.read(cx);
            (buffer.is_dirty() || buffer.has_conflict())
                && buffer
                    .file()
                    .and_then(|file| file.as_local())
                    .is_some_and(|file| {
                        let path = file.abs_path(cx);
                        model.owns(&path) && path.extension().is_some_and(|ext| ext == "java")
                    })
        }),
        "{}",
        i18n::t("Save changes before running Java tests")
    );
    Ok(scope)
}

fn visible(project: &Project, scope: &Scope, file: &Path, cx: &App) -> bool {
    let Some(path) = project.find_project_path(file, cx) else {
        return false;
    };
    let Some(tree) = project.worktree_for_id(scope.tree, cx) else {
        return false;
    };
    let settings = WorktreeSettings::get(Some((&path).into()), cx);
    path.worktree_id == scope.tree
        && scope.access.allows(file)
        && !project.is_generated_java(file)
        && !settings.is_path_private(&path.path)
        && !settings.is_path_excluded(&path.path)
        && !settings.is_path_hidden(&path.path)
        && path.path.ancestors().all(|ancestor| {
            tree.read(cx).entry_for_path(ancestor).is_some_and(|entry| {
                !entry.is_hidden
                    && !entry.is_ignored
                    && !entry.is_private
                    && !entry.is_external
                    && !entry.is_fifo
                    && entry.canonical_path.is_none()
            })
        })
}

impl Project {
    pub fn gradle_test_targets(
        &self,
        model: Arc<GradleProject>,
        task: TestTask,
        cx: &mut Context<Self>,
    ) -> Task<Result<Vec<GradleTestTarget>>> {
        cx.spawn(async move |project, cx| {
            use futures::StreamExt as _;
            // A test root may be below an unexpanded folder. Only visit directories
            // on the route to this suite and beneath its imported source roots.
            let mut visited = BTreeSet::new();
            loop {
                let pending =
                    project.update(cx, |project, cx| {
                        let scope = test_scope(project, &model, &task, cx)?;
                        let source = task.source(&model)?;
                        let tree = project.worktree_for_id(model.tree, cx).context(changed())?;
                        let tree = tree.read(cx);
                        let paths =
                            tree.directories(false, 0)
                                .filter(|entry| entry.kind.is_unloaded())
                                .filter_map(|entry| {
                                    let path = tree.absolutize(&entry.path);
                                    (source.java.iter().any(|root| {
                                        root.starts_with(&path) || path.starts_with(root)
                                    }) && visible(project, &scope, &path, cx))
                                    .then(|| entry.path.clone())
                                })
                                .take(2049)
                                .collect::<Vec<_>>();
                        if paths.is_empty() {
                            return anyhow::Ok(None);
                        }
                        ensure!(
                            paths.len() + visited.len() <= 2048
                                && paths.iter().all(|path| visited.insert(path.clone())),
                            "{}",
                            unavailable()
                        );
                        Ok(Some(
                            tree.as_local()
                                .context(changed())?
                                .refresh_entries_for_paths(paths),
                        ))
                    })??;
                let Some(mut pending) = pending else { break };
                pending.next().await;
            }
            let (revision, fs, files) = project.update(cx, |project, cx| {
                let scope = test_scope(project, &model, &task, cx)?;
                let source = task.source(&model)?;
                let tree = project.worktree_for_id(model.tree, cx).context(changed())?;
                let tree = tree.read(cx);
                let mut files = Vec::new();
                for entry in tree
                    .files(false, 0)
                    .filter(|entry| entry.path.extension() == Some("java"))
                {
                    let path = tree.absolutize(&entry.path);
                    if !source.java.iter().any(|root| path.starts_with(root))
                        || !visible(project, &scope, &path, cx)
                    {
                        continue;
                    }
                    let owners = model
                        .modules
                        .iter()
                        .flat_map(|module| &module.source_sets)
                        .flat_map(|set| &set.java)
                        .filter(|root| path.starts_with(root))
                        .count();
                    ensure!(owners == 1 && files.len() < 2048, "{}", unavailable());
                    files.push(path);
                }
                anyhow::Ok((
                    project.java_source_revision(model.tree),
                    project.fs().clone(),
                    files,
                ))
            })??;
            let classes = cx
                .background_spawn(async move {
                    let mut remaining = 32 * 1024 * 1024usize;
                    let mut classes = BTreeMap::new();
                    for path in files {
                        let source = read_document(&path, &fs).await.ok().context(changed())?;
                        remaining = remaining.checked_sub(source.len()).context(unavailable())?;
                        if let Some(class) = TestClass::parse(path, &source.to_string()) {
                            ensure!(
                                classes
                                    .insert(class.name.clone(), Arc::new(class))
                                    .is_none(),
                                "{}",
                                unavailable()
                            );
                        }
                    }
                    anyhow::Ok(classes)
                })
                .await?;
            project.update(cx, |project, cx| {
                let scope = test_scope(project, &model, &task, cx)?;
                ensure!(
                    project.java_source_revision(model.tree) == revision,
                    "{}",
                    changed()
                );
                let mut targets = Vec::new();
                for class in classes.into_values() {
                    ensure!(visible(project, &scope, &class.path, cx), "{}", changed());
                    let target = GradleTestTarget {
                        class,
                        model: model.clone(),
                        task: task.clone(),
                        method: None,
                    };
                    targets.push(target.clone());
                    targets.extend(
                        target
                            .class
                            .methods
                            .keys()
                            .filter_map(|name| target.select(name)),
                    );
                    ensure!(targets.len() <= 16384, "{}", unavailable());
                }
                Ok(targets)
            })?
        })
    }

    pub fn run_gradle_test(
        &mut self,
        target: GradleTestTarget,
        cx: &mut Context<Self>,
    ) -> Task<Result<Arc<GradleTestReport>>> {
        cx.spawn(async move |project, cx| {
            let model = target.model.clone();
            let (scope, operation, worker, revision) = project.update(cx, |project, cx| {
                let scope = target.validate(project, cx)?;
                let (operation, worker) = project.gradle.begin(model.tree, &model.root)?;
                anyhow::Ok((
                    scope,
                    operation,
                    worker,
                    project.java_source_revision(model.tree),
                ))
            })??;
            let executor = cx.background_executor().clone();
            let signal = operation.cancelled.clone();
            let selected = target.clone();
            let (outcome, cases) = supervise(
                worker,
                async move { run(&scope, &selected, signal, executor).await },
                cx,
            )
            .await?;
            project.update(cx, |project, cx| {
                target.validate(project, cx)?;
                ensure!(
                    project.java_source_revision(model.tree) == revision,
                    "{}",
                    changed()
                );
                let cancelled = operation.cancelled.is_closed();
                Ok(Arc::new(GradleTestReport {
                    outcome: if cancelled {
                        TestOutcome::Cancelled
                    } else {
                        outcome
                    },
                    cases: if cancelled { vec![] } else { cases },
                    target,
                    revision,
                }))
            })?
        })
    }

    pub fn open_gradle_test_case(
        &mut self,
        report: Arc<GradleTestReport>,
        index: usize,
        cx: &mut Context<Self>,
    ) -> Task<Result<crate::Location>> {
        cx.spawn(async move |project, cx| {
            let case = report.cases.get(index).context(unavailable())?;
            let target = &report.target;
            let line = case
                .line
                .or_else(|| target.class.methods.get(&case.name).copied().flatten())
                .context(unavailable())?;
            let validate = |project: &Project, cx: &mut App| {
                target.validate(project, cx)?;
                ensure!(
                    report.current(project, cx) && line > 0 && line <= target.class.lines,
                    "{}",
                    changed()
                );
                anyhow::Ok(())
            };
            let buffer = project
                .update(cx, |project, cx| {
                    validate(project, cx)?;
                    anyhow::Ok(project.open_local_buffer(target.path(), cx))
                })??
                .await?;
            project.update(cx, |project, cx| {
                validate(project, cx)?;
                let document = buffer.read(cx);
                ensure!(
                    document.file().is_some_and(|file| !file.is_private()
                        && file
                            .as_local()
                            .is_some_and(|file| file.abs_path(cx) == target.path()))
                        && <[u8; 32]>::from(Sha256::digest(document.text())) == target.class.digest,
                    "{}",
                    changed()
                );
                let at = document.anchor_before(text::Point::new(line - 1, 0));
                Ok(crate::Location {
                    buffer,
                    range: at..at,
                })
            })?
        })
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Events {
    id: String,
    task: String,
    source_set: String,
    class_name: String,
    method: Option<String>,
    total: usize,
    failed: usize,
    skipped: usize,
    truncated: bool,
    unexpected: bool,
    cases: Vec<Case>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Case {
    method: String,
    status: String,
    duration: u64,
    line: Option<u32>,
}

impl Events {
    fn finish(self, id: &str, target: &GradleTestTarget) -> Option<(TestOutcome, Vec<TestCase>)> {
        if self.id != id
            || self.task != target.task.task
            || self.source_set != target.task.source_set
            || self.class_name != target.class()
            || self.method != target.method
            || self.unexpected
        {
            return None;
        }
        if self.truncated || self.cases.len() > MAX_CASES {
            return Some((TestOutcome::Truncated, Vec::new()));
        }
        if self.total != self.cases.len() {
            return None;
        }
        let mut failed = 0;
        let mut skipped = 0;
        let mut cases = Vec::new();
        let mut outcome = if self.total == 0 {
            TestOutcome::NoTarget
        } else {
            TestOutcome::AllSkipped
        };
        for event in self.cases {
            if target.method().is_some_and(|name| name != event.method)
                || !target.class.methods.contains_key(&event.method)
                || event
                    .line
                    .is_some_and(|line| line == 0 || line > target.class.lines)
            {
                return None;
            }
            let (status, result) = match event.status.as_str() {
                "SUCCESS" => (TestStatus::Passed, TestOutcome::Passed),
                "SKIPPED" => {
                    skipped += 1;
                    (TestStatus::Skipped, TestOutcome::AllSkipped)
                }
                "FAILURE" => {
                    failed += 1;
                    (TestStatus::Failed, TestOutcome::Failed)
                }
                _ => return None,
            };
            outcome = outcome.merge(result);
            cases.push(TestCase {
                class: self.class_name.clone(),
                name: event.method,
                status,
                duration_ms: event.duration,
                message: None,
                line: event.line,
            });
        }
        (failed == self.failed && skipped == self.skipped).then_some((outcome, cases))
    }
}

fn read_events(path: &Path, id: &str, target: &GradleTestTarget) -> (TestOutcome, Vec<TestCase>) {
    let missing = (TestOutcome::MissingReport, Vec::new());
    if runner::check_file(path).is_err() {
        return missing;
    }
    let Ok(file) = fs::File::open(path) else {
        return missing;
    };
    let mut bytes = Vec::new();
    if file.take(MAX_REPORT + 1).read_to_end(&mut bytes).is_err() {
        return missing;
    }
    if bytes.len() as u64 > MAX_REPORT {
        return (TestOutcome::Truncated, Vec::new());
    }
    serde_json::from_slice::<Events>(&bytes)
        .ok()
        .and_then(|events| events.finish(id, target))
        .unwrap_or(missing)
}

async fn run(
    scope: &Scope,
    target: &GradleTestTarget,
    cancelled: async_channel::Receiver<()>,
    executor: gpui::BackgroundExecutor,
) -> Result<(TestOutcome, Vec<TestCase>)> {
    let model = &target.model;
    let source = target.task.source(model)?;
    let mut java = source.java.clone();
    java.sort_unstable();
    let mut classes = source.classes.clone();
    classes.sort_unstable();
    let id = format!("{:032x}", rand::random::<u128>());
    let directory = runner::private_directory()?;
    let path = directory.path().canonicalize()?;
    let module = target
        .task
        .module()
        .and_then(|path| model.module(path))
        .context(changed())?;
    let selection = serde_json::json!({
        "buildPath":module.build_path,
        "id":id, "task":target.task.task, "sourceSet":target.task.source_set, "java":java, "classes":classes,
        "selector":target.selector(), "className":target.class(), "method":target.method(),
        "fileName":target.path().file_name().and_then(|value| value.to_str()).context(unavailable())?,
        "methods":target.class.methods.keys().collect::<Vec<_>>()
    });
    fs::File::create_new(path.join("selection.json"))?
        .write_all(&serde_json::to_vec(&selection)?)?;
    let mut command = runner::command(
        scope,
        &model.root,
        &model.executable,
        &model.origin.selection,
    )?;
    composite::bind_task(
        &mut command,
        &path,
        model,
        &target.task.task,
        Some(&target.selector()),
    )?;
    runner::test_script(&mut command, &path)?;
    command
        .arg("--rerun-tasks")
        .arg(&target.task.task)
        .arg("--tests")
        .arg(target.selector());
    let validate = || {
        model
            .origin
            .recheck(scope, &model.root, &model.executable)?;
        runner::check_file(target.path())?;
        let mut text = String::new();
        fs::File::open(target.path())?
            .take(MAX_REPORT + 1)
            .read_to_string(&mut text)?;
        let text = text
            .trim_start_matches('\u{feff}')
            .replace("\r\n", "\n")
            .replace('\r', "\n");
        ensure!(
            <[u8; 32]>::from(Sha256::digest(text)) == target.class.digest,
            "{}",
            changed()
        );
        anyhow::Ok(())
    };
    validate()?;
    let Some(status) = process::execute_status(command, false, cancelled, executor).await? else {
        return Ok((TestOutcome::Cancelled, Vec::new()));
    };
    validate()?;
    let (mut outcome, cases) = read_events(&path.join("result.json"), &id, target);
    if !status.success() && outcome != TestOutcome::NoTarget {
        outcome = outcome.merge(TestOutcome::Failed);
    }
    Ok((outcome, cases))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn only_complete_events_for_this_invocation_can_pass() -> Result<()> {
        let directory = runner::private_directory()?;
        let root = directory.path().canonicalize()?;
        let path = root.join("result.json");
        let task = TestTask {
            task: ":test".to_owned(),
            source_set: "test".to_owned(),
        };
        let model = runner::sample(
            WorktreeId::from_usize(1),
            root.clone(),
            Selection::default(),
            &serde_json::to_vec(&json!({
                "schema":1,"gradleVersion":"8.5","jvmVersion":17,"jvmHome":root.join("jdk"),"incomplete":false,
                "testTasks":[{"task":":test","sourceSet":"test"}],
                "modules":[{"path":":","name":"app","directory":root,"incomplete":false,
                    "sourceSets":[{"name":"test","test":true,"java":[root.join("spec")],"classes":[root.join("classes")],"resources":[]}],
                    "catalogs":[],"dependencies":[],"tasks":[":test"]}]
            }))?,
        )?;
        let class = TestClass::parse(
            root.join("spec/WelcomeTest.java"),
            include_str!("fixtures/multiproject/app/src/test/java/sample/app/WelcomeTest.java"),
        )
        .context("declaration")?;
        let target = GradleTestTarget {
            model: Arc::new(model),
            task,
            class: Arc::new(class),
            method: None,
        };
        for invalid in ["*", " -Pother=x", "unknown", "usesFallbackRecipient --scan"] {
            assert!(target.select(invalid).is_none());
        }
        let target = target
            .select("usesFallbackRecipient")
            .context("known method")?;
        let ok = json!({
            "id":"this-run","task":":test","sourceSet":"test","className":"sample.app.WelcomeTest",
            "method":"usesFallbackRecipient","total":1,"failed":0,"skipped":0,"truncated":false,"unexpected":false,
            "cases":[{"method":"usesFallbackRecipient","status":"SUCCESS","duration":14,"line":null}]
        });
        let result = |events: &serde_json::Value| -> Result<TestOutcome> {
            fs::write(&path, serde_json::to_vec(events)?)?;
            Ok(read_events(&path, "this-run", &target).0)
        };
        assert_eq!(
            read_events(&path, "this-run", &target).0,
            TestOutcome::MissingReport
        );
        assert_eq!(result(&ok)?, TestOutcome::Passed);
        for (name, value) in [
            ("id", json!("old-run")),
            ("task", json!(":other:test")),
            ("sourceSet", json!("other")),
            ("className", json!("other.WelcomeTest")),
            ("total", json!(2)),
            ("unexpected", json!(true)),
        ] {
            let mut broken = ok.clone();
            broken[name] = value;
            assert_eq!(result(&broken)?, TestOutcome::MissingReport, "{name}");
        }
        let mut broken = ok.clone();
        broken["cases"][0]["method"] = json!("formatsNormalizedName");
        assert_eq!(result(&broken)?, TestOutcome::MissingReport);
        broken["truncated"] = json!(true);
        assert_eq!(result(&broken)?, TestOutcome::Truncated);
        let mut skipped = ok;
        skipped["cases"][0]["status"] = json!("SKIPPED");
        skipped["skipped"] = json!(1);
        assert_eq!(result(&skipped)?, TestOutcome::AllSkipped);
        skipped["cases"] = json!([]);
        skipped["skipped"] = json!(0);
        skipped["total"] = json!(0);
        assert_eq!(result(&skipped)?, TestOutcome::NoTarget);
        Ok(())
    }
}
