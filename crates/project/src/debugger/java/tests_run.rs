use super::*;
use crate::{
    Event, File, PathChange, ProjectPath,
    java_context::TestRelation,
    java_project::JavaRootKind,
    maven::{
        MavenStore,
        test_run::{
            TestCase, TestReport, TestRequest, TestStatus,
            junit::{AdapterCache, Platform},
        },
    },
};
use futures::{
    FutureExt as _,
    future::{AbortHandle, Abortable},
};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Default, Clone)]
pub enum TestState {
    #[default]
    Idle,
    Running {
        tree: WorktreeId,
        label: String,
    },
    Finished(Arc<JavaTestResult>),
    Failed {
        tree: WorktreeId,
        message: String,
    },
}

pub struct JavaTestResult {
    pub tree: WorktreeId,
    pub revision: u64,
    pub version: JavaSemanticVersion,
    pub source_revision: u64,
    pub selectors: Vec<String>,
    generation: u64,
    runtime: TestRuntime,
    pub module: String,
    pub label: String,
    pub spec: TestSpec,
    pub report: TestReport,
    pub failed: Option<TestSpec>,
    pub locations: Vec<Option<(PathBuf, u32)>>,
    relation: Option<TestRelation>,
}

struct TestRuntime {
    directory: PathBuf,
    installation: java_runtime::JdkInstallation,
    selection: java_runtime::JdkSelection,
    trust: crate::trusted_worktrees::WorktreeTrustVersion,
}

impl TestRuntime {
    fn current(&self, project: &Project, tree: WorktreeId, label: &str, cx: &App) -> bool {
        let Some(snapshot) = project
            .java_project(tree)
            .and_then(|state| state.snapshot())
        else {
            return false;
        };
        let Some(module) = snapshot.module(&self.directory) else {
            return false;
        };
        if crate::trusted_worktrees::TrustedWorktrees::try_get_global(cx).and_then(|store| {
            store
                .read(cx)
                .worktree_trust_version(&project.worktree_store(), tree, cx)
        }) != Some(self.trust)
        {
            return false;
        }
        // Resolving the selected settings is cheap. The executable and the JDK
        // release metadata are checked again off the UI thread before launch.
        let defaults = settings::JdkSettingsContent::default();
        let settings = cx
            .try_global::<settings::SettingsStore>()
            .and_then(|store| store.get_content_for_file(settings::SettingsFile::User))
            .and_then(|settings| settings.jdk.as_ref())
            .unwrap_or(&defaults);
        run_jdk_selection(snapshot, module, settings, label) == self.selection
    }
}

impl JavaTestResult {
    pub fn jdk_major(&self) -> u32 {
        self.runtime.installation.major
    }

    pub fn failed_selection(&self) -> Option<(&TestSpec, Option<&TestRelation>)> {
        let failed = self.failed.as_ref()?;
        if let Some(relation) = &self.relation {
            // A reviewed run can only repeat its original method. The generic
            // failed selector is allowed to span several methods and classes.
            if !failed.repeats_method(&self.spec)
                || !relation.matches_selection(self.version, &self.module, &self.spec)
            {
                return None;
            }
            Some((&self.spec, Some(relation)))
        } else {
            Some((failed, None))
        }
    }

    pub fn is_current(&self, project: &Project, cx: &App) -> bool {
        project.java_runs.generation == self.generation
            && project.java_runs.current_source_revision
                == Some(project.java_source_revision(self.tree))
            && project.java_semantic_state(self.tree, None)
                == JavaSemanticState::Ready(self.version)
            && self.runtime.current(project, self.tree, &self.label, cx)
            && self.relation.as_ref().is_none_or(|relation| {
                self.source_revision == relation.source_revision
                    && self.selectors == self.spec.names
                    && relation.matches_selection(self.version, &self.module, &self.spec)
                    && relation.is_current(project, cx)
            })
    }
}

impl TestSpec {
    fn repeats_method(&self, original: &Self) -> bool {
        self.scope == TestScope::Failed
            && original.scope == TestScope::Method
            && self.names.len() == 1
            && self.names == original.names
            && self.integration == original.integration
    }
}

impl TestRelation {
    pub(super) fn matches_selection(
        &self,
        version: JavaSemanticVersion,
        module: &str,
        spec: &TestSpec,
    ) -> bool {
        let [selector] = spec.names.as_slice() else {
            return false;
        };
        self.version == version
            && self.module() == module
            && spec.scope == TestScope::Method
            && selector.split_once('#') == Some((self.class(), self.method()))
    }
}

#[derive(Default)]
struct TestInputs {
    roots: BTreeMap<PathBuf, Option<JavaRootKind>>,
}

impl TestInputs {
    fn for_module(snapshot: &JavaProjectSnapshot, module: &Path) -> Self {
        let mut pending = vec![module];
        let mut seen = BTreeSet::new();
        let mut inputs = Self::default();
        while let Some(directory) = pending.pop() {
            if !seen.insert(directory) {
                continue;
            }
            if let Some(dependencies) = snapshot.graph().dependencies(directory) {
                pending.extend(dependencies.iter().map(PathBuf::as_path));
            }
            if let Some(module) = snapshot.module(directory) {
                for root in &module.roots {
                    if let Ok(path) = root.path.strip_prefix(&snapshot.root) {
                        inputs.roots.insert(
                            path.to_owned(),
                            root.generated.is_none().then_some(root.kind),
                        );
                    }
                }
            }
        }
        inputs
    }

    fn contains(&self, path: &Path) -> bool {
        let kind = path
            .ancestors()
            .find_map(|directory| self.roots.get(directory));
        match kind {
            Some(Some(JavaRootKind::Resource)) => true,
            Some(Some(_)) => path
                .extension()
                .is_some_and(|extension| extension == "java"),
            _ => false,
        }
    }

    fn changed(
        &self,
        project: &Project,
        tree: WorktreeId,
        event: &Event,
        cx: &App,
    ) -> Option<bool> {
        match event {
            Event::BufferEdited { buffer_id, .. } => {
                let buffer = project.buffer_store().read(cx).get(*buffer_id)?;
                let file = File::from_dyn(buffer.read(cx).file())?;
                (file.worktree_id(cx) == tree).then(|| self.contains(&file.path.as_std_path()))
            }
            Event::WorktreeUpdatedEntries(id, changes) if *id == tree => {
                Some(changes.iter().any(|(path, _, change)| {
                    *change != PathChange::Loaded && self.contains(&path.as_std_path())
                }))
            }
            _ => None,
        }
    }
}

#[derive(Default)]
pub(crate) struct Runs {
    adapter: AdapterCache,
    mapping: Option<AbortHandle>,
    current: TestState,
    pub(super) owner: Option<(WeakEntity<MavenStore>, u64)>,
    generation: u64,
    current_source_revision: Option<u64>,
    _watch_inputs: Option<gpui::Subscription>,
}

impl Project {
    pub fn java_tests(&self) -> &TestState {
        &self.java_runs.current
    }

    pub(crate) fn java_test_inputs_current(&self, job: u64, tree: WorktreeId, cx: &App) -> bool {
        self.java_runs
            .owner
            .as_ref()
            .is_some_and(|(_, current)| *current == job)
            && matches!(self.java_tests(), TestState::Running {tree:active,..} if *active==tree)
            && self.java_runs.current_source_revision == Some(self.java_source_revision(tree))
            && !self.buffer_store().read(cx).buffers().any(|buffer| {
                let buffer = buffer.read(cx);
                buffer.is_dirty()
                    && File::from_dyn(buffer.file())
                        .is_some_and(|file| file.worktree_id(cx) == tree)
            })
    }

    /// Reports the declaration ranges that led to the selected method, not
    /// coverage of its branches. An independent run cannot satisfy this check.
    pub fn java_verified_test_lines(
        &self,
        path: &ProjectPath,
        cx: &App,
    ) -> Option<Vec<std::ops::Range<u32>>> {
        let TestState::Finished(result) = self.java_tests() else {
            return None;
        };
        let relation = result.relation.as_ref()?;
        let selector = result.selectors.first()?;
        if !self.is_local()
            || self.is_shared()
            || self.is_read_only(cx)
            || !result.is_current(self, cx)
            || &relation.source != path
            || result.report.is_invocation_run()
            || result.report.completed_outcome()
                != Some(crate::maven::test_run::TestOutcome::Passed)
            || !whole_method_passed(&result.report.cases, selector)
        {
            return None;
        }
        Some(vec![relation.lines.clone()])
    }

    pub fn cancel_java_tests(&mut self, cx: &mut Context<Self>) {
        if let Some(mapping) = &self.java_runs.mapping {
            mapping.abort();
        }
        if let Some((maven, id)) = &self.java_runs.owner
            && let Some(maven) = maven.upgrade()
        {
            let id = *id;
            cx.defer(move |cx| maven.update(cx, |maven, cx| maven.cancel_java_tests(id, cx)));
        }
    }
}

fn whole_method_passed(cases: &[TestCase], selector: &str) -> bool {
    !cases.is_empty() && cases.iter().all(|case| passed_method(case, selector))
}

fn passed_method(case: &TestCase, selector: &str) -> bool {
    case.status == TestStatus::Passed
        && selector
            .split_once('#')
            .is_some_and(|(class, method)| case.class == class && case.method() == Some(method))
}

pub(super) struct TestFork {
    pub ready: async_channel::Receiver<(u32, u16)>,
    pub reaped: async_channel::Receiver<()>,
    pub endpoint: Option<(u32, u16)>,
    pub java: PathBuf,
    pub module: PathBuf,
    pub id: u64,
    pub(super) cancel: async_channel::Sender<bool>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TestRerun {
    Selection,
    Failed,
}

enum Attempt {
    Initial { debug: bool },
    Rerun(Arc<JavaTestResult>, TestRerun),
}

impl Attempt {
    fn check(&self, project: &Project, cx: &App) -> Result<()> {
        if let Self::Rerun(original, _) = self {
            ensure!(
                matches!(project.java_tests(), TestState::Finished(current) if Arc::ptr_eq(current, original))
                    && original.is_current(project, cx),
                "The test result changed. Run the method again."
            );
        }
        Ok(())
    }
}

impl JavaCatalog {
    pub fn rerun(
        &self,
        original: Arc<JavaTestResult>,
        scope: TestRerun,
        cx: &mut App,
    ) -> Task<Result<()>> {
        let catalog = self.clone();
        cx.spawn(async move |cx| {
            ensure!(
                catalog.tree == original.tree
                    && catalog.binding.version == original.version
                    && catalog.revision == original.revision,
                "The test result changed. Run the method again."
            );
            let (spec, relation) = match scope {
                TestRerun::Selection => (&original.spec, original.relation.as_ref()),
                TestRerun::Failed => original
                    .failed_selection()
                    .context("No current failed tests")?,
            };
            catalog
                .start_attempt(
                    original.module.clone(),
                    spec.clone(),
                    original.label.clone(),
                    Attempt::Rerun(original.clone(), scope),
                    relation.cloned(),
                    cx,
                )
                .await?;
            Ok(())
        })
    }

    pub fn run(
        &self,
        module: String,
        spec: TestSpec,
        label: String,
        cx: &mut App,
    ) -> Task<Result<()>> {
        self.run_with_relation(module, spec, label, None, cx)
    }

    pub fn run_with_relation(
        &self,
        module: String,
        spec: TestSpec,
        label: String,
        relation: Option<TestRelation>,
        cx: &mut App,
    ) -> Task<Result<()>> {
        let catalog = self.clone();
        cx.spawn(async move |cx| {
            catalog
                .start_with_relation(module, spec, label, false, relation, cx)
                .await?;
            Ok(())
        })
    }

    pub(super) async fn start(
        &self,
        module: String,
        spec: TestSpec,
        label: String,
        debug: bool,
        cx: &mut AsyncApp,
    ) -> Result<Option<TestFork>> {
        self.start_with_relation(module, spec, label, debug, None, cx)
            .await
    }

    pub(super) async fn start_with_relation(
        &self,
        module: String,
        spec: TestSpec,
        label: String,
        debug: bool,
        relation: Option<TestRelation>,
        cx: &mut AsyncApp,
    ) -> Result<Option<TestFork>> {
        self.start_attempt(
            module,
            spec,
            label,
            Attempt::Initial { debug },
            relation,
            cx,
        )
        .await
    }

    async fn start_attempt(
        &self,
        module: String,
        spec: TestSpec,
        label: String,
        attempt: Attempt,
        relation: Option<TestRelation>,
        cx: &mut AsyncApp,
    ) -> Result<Option<TestFork>> {
        let binding = &self.binding;
        binding.server(cx)?;
        let (debug, retry) = match &attempt {
            Attempt::Initial { debug } => (*debug, None),
            Attempt::Rerun(original, scope) => {
                binding
                    .project
                    .read_with(cx, |project, cx| attempt.check(project, cx))??;
                (
                    false,
                    if *scope == TestRerun::Failed {
                        original.report.retry.clone()
                    } else {
                        None
                    },
                )
            }
        };
        if let Some(relation) = &relation {
            ensure!(
                relation.matches_selection(binding.version, &module, &spec)
                    && binding
                        .project
                        .read_with(cx, |project, cx| relation.is_current(project, cx))?,
                "The related test has changed. Analyze the method again"
            );
        }
        let selectors = self
            .selectors(&module, &spec, relation.as_ref(), cx)
            .await?;
        let class = selectors
            .first()
            .and_then(|name| name.split('#').next())
            .context("No test selected")?;
        let first = self
            .classes
            .iter()
            .find(|entry| entry.module == module && entry.class == class)
            .context("Test class disappeared")?;
        let paths = binding.classpath(&module, &first.path, true, cx).await?;
        let owner = binding.module(&module)?;
        ensure!(
            owner.kind == crate::java_project::JavaProjectKind::Maven,
            "This test runner requires a Maven module"
        );
        ensure!(
            owner.roots.iter().filter(|root| root.test).any(|root| root
                .output
                .as_ref()
                .or(owner.output.as_ref())
                .is_some_and(
                    |path| paths.classpaths.contains(path) || paths.modulepaths.contains(path)
                )),
            "JDT test classpath does not contain this module's output"
        );
        let installation = binding.runtime(&module, &label, None, cx).await?;
        if let Attempt::Rerun(original, _) = &attempt {
            ensure!(
                original.runtime.installation == installation
                    && original.runtime.directory == owner.directory,
                "The test JDK changed. Start a new run from Tests."
            );
        }
        let java = installation.java_executable();
        let runtime = TestRuntime {
            directory: owner.directory.clone(),
            installation,
            selection: run_jdk_selection(&binding.snapshot, owner, &binding.jdks, &label),
            trust: binding.trust,
        };
        let test_output = owner.directory.join("target/test-classes");
        let can_record = !debug
            && !spec.integration
            && paths.modulepaths.is_empty()
            && paths.classpaths.contains(&test_output)
            && paths.classpaths.iter().all(|path| !path.ends_with("*"))
            && owner.roots.iter().any(|root| {
                root.test && root.output.as_ref().or(owner.output.as_ref()) == Some(&test_output)
            })
            && {
                let supported = self
                    .classes
                    .iter()
                    .filter(|class| {
                        class.module == module
                            && matches!(class.engine.as_str(), "JUnit 5" | "JUnit 6")
                    })
                    .map(|class| class.class.as_str())
                    .collect::<BTreeSet<_>>();
                selectors.iter().all(|selector| {
                    let name = selector
                        .split_once('#')
                        .map_or(selector.as_str(), |(name, _)| name);
                    supported.contains(name)
                })
            };
        ensure!(
            retry.is_none() || can_record,
            "The JUnit runtime or test changed. Run the method again."
        );
        let precise = retry.is_some();
        let platform = if can_record {
            let cache = binding
                .project
                .read_with(cx, |project, _| project.java_runs.adapter.clone())?;
            Some(Platform {
                classpath: paths.classpaths.into(),
                repository: None,
                retry,
                cache,
            })
        } else {
            None
        };
        let request = TestRequest {
            platform,
            module: owner.directory.clone(),
            selectors: selectors.clone(),
            integration: spec.integration,
            java: java.clone(),
            debug_port: debug.then_some(0),
        };
        if let Some(relation) = &relation {
            let fs = binding.project.read_with(cx, |project, cx| {
                ensure!(
                    relation.is_current(project, cx),
                    "The related test has changed. Analyze the method again"
                );
                anyhow::Ok(project.fs().clone())
            })??;
            relation.verify_checkout(fs.as_ref()).await?;
        }
        let maven = binding.project.update(cx, |project, cx| {
            binding.check(project, cx)?;
            attempt.check(project, cx)?;
            if let Some(relation) = &relation {
                ensure!(
                    selectors == spec.names && relation.is_current(project, cx),
                    "The related test has changed. Analyze the method again"
                );
            }
            ensure!(
                project.java_runs.owner.is_none(),
                "A Java test run is already active"
            );
            ensure!(
                !project.buffer_store().read(cx).buffers().any(|buffer| {
                    let buffer = buffer.read(cx);
                    buffer.is_dirty()
                        && buffer
                            .file()
                            .and_then(|file| file.as_local())
                            .is_some_and(|file| {
                                file.abs_path(cx).starts_with(&binding.snapshot.root)
                            })
                }),
                "Save changes before running Java tests"
            );
            anyhow::Ok(project.maven(cx))
        })??;
        let run = maven.update(cx, |store, cx| {
            store.run_java_tests(request, relation.clone(), cx)
        })?;
        let id = run.id;
        let inputs = TestInputs::for_module(&binding.snapshot, &owner.directory);
        let tree = binding.tree;
        let (mapping, registration) = AbortHandle::new_pair();
        let (generation, source_revision) = binding.project.update(cx, |project, cx| {
            project.java_runs.generation += 1;
            let source_revision = project.java_source_revision(tree);
            project.java_runs.current_source_revision = Some(source_revision);
            // Ignore compiler output and unrelated modules. Once a selected input
            // changes, restoring its contents cannot certify this invocation again.
            project.java_runs._watch_inputs = Some(cx.subscribe_self(move |project, event, cx| {
                if project.java_runs.current_source_revision.is_some()
                    && let Some(changed) = inputs.changed(project, tree, event, cx)
                {
                    project.java_runs.current_source_revision =
                        (!changed).then(|| project.java_source_revision(tree));
                    if changed {
                        cx.notify();
                    }
                }
            }));
            project.java_runs.owner = Some((maven.downgrade(), id));
            project.java_runs.mapping = Some(mapping);
            project.java_runs.current = TestState::Running {
                tree: binding.tree,
                label: if precise {
                    format!("{module} · JUnit Platform")
                } else {
                    label.clone()
                },
            };
            cx.notify();
            (project.java_runs.generation, source_revision)
        })?;
        let (cancel, cancelled) = async_channel::bounded(1);
        let (done, reaped) = async_channel::bounded(1);
        let catalog = self.clone();
        cx.spawn(async move |cx| {
            let result = if debug {
                futures::select_biased! {
                    report=run.result.recv().fuse()=>report,
                    ended=cancelled.recv().fuse()=>{
                        if ended==Ok(true) {
                            // The debugger can finish before Surefire flushes its report.
                            // Do not leave a still-suspended fork behind indefinitely.
                            futures::select_biased!{
                                report=run.result.recv().fuse()=>report,
                                _=cx.background_executor().timer(Duration::from_secs(20)).fuse()=>{
                                    maven.update(cx,|store,cx|store.cancel_java_tests(id,cx));
                                    run.result.recv().await
                                }
                            }
                        } else {
                            maven.update(cx,|store,cx|store.cancel_java_tests(id,cx));
                            run.result.recv().await
                        }
                    }
                }
            } else {
                run.result.recv().await
            };
            done.close();
            let result = async {
                let mut report = result.context("Java test run ended before publication")??;
                catalog.binding.server(cx)?;
                // Maven may have already reaped the child by the time the user
                // stops the run. Keep ownership until the JDT lookups also end.
                let mapping = async {
                    let mut methods = BTreeMap::new();
                    for case in &report.cases {
                        if !methods.contains_key(&case.class)
                            && let Some(class) = catalog
                                .classes
                                .iter()
                                .find(|class| class.module == module && class.class == case.class)
                        {
                            let candidates = Self::method_list(&catalog.binding, class, cx)
                                .await
                                .unwrap_or_default();
                            methods.insert(case.class.clone(), (class.clone(), candidates));
                        }
                    }
                    map_results(&report.cases, &methods, spec.integration)
                };
                let (locations, failed) = match Abortable::new(mapping, registration).await {
                    Ok(mapped) => mapped,
                    Err(_) => {
                        report = TestReport::cancelled();
                        (Vec::new(), None)
                    }
                };
                catalog.binding.server(cx)?;
                let failed = failed.filter(|_| report.complete);
                anyhow::Ok(Arc::new(JavaTestResult {
                    tree: catalog.tree,
                    revision: catalog.revision,
                    version: catalog.binding.version,
                    source_revision,
                    selectors,
                    relation,
                    generation,
                    runtime,
                    module,
                    label,
                    spec,
                    report,
                    failed,
                    locations,
                }))
            }
            .await;
            if let Some(project) = catalog.binding.project.upgrade() {
                project.update(cx, |project, cx| {
                    if project.java_runs.generation == generation {
                        project.java_runs.owner = None;
                        project.java_runs.mapping = None;
                        project.java_runs.current = match result {
                            Ok(report) => TestState::Finished(report),
                            Err(error) => TestState::Failed {
                                tree: catalog.tree,
                                message: error.to_string(),
                            },
                        };
                        cx.notify();
                    }
                });
            }
        })
        .detach();
        Ok(debug.then_some(TestFork {
            ready: run.ready,
            java,
            module: owner.directory.clone(),
            endpoint: None,
            id,
            reaped,
            cancel,
        }))
    }
}

type Locations = Vec<Option<(PathBuf, u32)>>;
fn map_results(
    cases: &[TestCase],
    methods: &BTreeMap<String, (TestClass, Vec<TestMethod>)>,
    integration: bool,
) -> (Locations, Option<TestSpec>) {
    let mut names = BTreeSet::new();
    let mut complete = true;
    let mut locations = Vec::with_capacity(cases.len());
    for case in cases {
        let source = methods.get(&case.class);
        let method = source.and_then(|(_, methods)| {
            let name = case.method()?;
            methods.iter().find(|method| method.name == name)
        });
        if matches!(case.status, TestStatus::Failed | TestStatus::Error) {
            if let Some(method) = method {
                names.insert(format!("{}#{}", case.class, method.name));
            } else {
                complete = false;
            }
        }
        locations.push(source.map(|(class, _)| {
            (
                class.path.clone(),
                case.line
                    .filter(|line| *line > 0)
                    .or_else(|| method.map(|method| method.line))
                    .unwrap_or(class.line),
            )
        }));
    }
    let failed = (complete && !names.is_empty()).then(|| TestSpec {
        scope: TestScope::Failed,
        names: names.into_iter().collect(),
        integration,
    });
    (locations, failed)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn related_test_retry_requires_the_original_method_and_runner() {
        let original = TestSpec {
            scope: TestScope::Method,
            names: vec!["shop.OrderTest#direct".into()],
            integration: false,
        };
        let mut failed = TestSpec {
            scope: TestScope::Failed,
            ..original.clone()
        };
        assert!(failed.repeats_method(&original));
        failed.integration = true;
        assert!(!failed.repeats_method(&original));
        failed.integration = false;
        failed.names.push("shop.OrderTest#another".into());
        assert!(!failed.repeats_method(&original));
        failed.names = vec!["other.OrderTest#direct".into()];
        assert!(!failed.repeats_method(&original));
    }

    #[test]
    fn test_run_invalidation_uses_the_deepest_input_root() {
        let inputs = TestInputs {
            roots: BTreeMap::from([
                ("shop/src".into(), Some(JavaRootKind::Source)),
                ("shop/src/generated".into(), None),
                ("shop/resources".into(), Some(JavaRootKind::Resource)),
                ("policy/src".into(), Some(JavaRootKind::Source)),
            ]),
        };
        for path in [
            "shop/src/Order.java",
            "policy/src/Cost.java",
            "shop/resources/test.yml",
        ] {
            assert!(inputs.contains(Path::new(path)), "{path}");
        }
        for path in [
            "shop/target/Order.class",
            "shop/target/surefire-reports/TEST-order.xml",
            "shop/src/generated/Bean.java",
            "other/src/Order.java",
        ] {
            assert!(!inputs.contains(Path::new(path)), "{path}");
        }
    }

    #[test]
    fn verified_test_identity_requires_the_exact_passing_method() {
        let mut case = TestCase {
            class: "shop.OrderTest".into(),
            name: "total[1]".into(),
            status: TestStatus::Passed,
            duration_ms: 1,
            message: None,
            line: None,
        };
        assert!(passed_method(&case, "shop.OrderTest#total"));
        assert!(!whole_method_passed(&[], "shop.OrderTest#total"));
        let mut other = case.clone();
        other.name = "total[2]".into();
        let mut invocations = [case.clone(), other];
        assert!(whole_method_passed(&invocations, "shop.OrderTest#total"));
        invocations[1].status = TestStatus::Skipped;
        assert!(!whole_method_passed(&invocations, "shop.OrderTest#total"));
        assert!(!passed_method(&case, "other.OrderTest#total"));
        assert!(!passed_method(&case, "shop.OrderTest#totalPrice"));
        case.name = "total{int}[2]".into();
        assert!(passed_method(&case, "shop.OrderTest#total"));
        case.name = "total[1]extra".into();
        assert!(!passed_method(&case, "shop.OrderTest#total"));
        case.name = "total{int}[2]".into();
        case.status = TestStatus::Skipped;
        assert!(!passed_method(&case, "shop.OrderTest#total"));
    }

    #[test]
    fn rerun_and_navigation_only_use_imported_source_identities() {
        let class = TestClass {
            module: "lib".into(),
            class: "p.ServiceTest".into(),
            path: "/source/ServiceTest.java".into(),
            line: 3,
            engine: "JUnit 5".into(),
        };
        let methods = BTreeMap::from([(
            class.class.clone(),
            (
                class.clone(),
                vec![TestMethod {
                    name: "test".into(),
                    line: 10,
                }],
            ),
        )]);
        let mut cases = vec![TestCase {
            class: class.class,
            name: "test(String)[1]".into(),
            status: TestStatus::Failed,
            line: Some(12),
            duration_ms: 5,
            message: None,
        }];
        let (locations, failed) = map_results(&cases, &methods, false);
        assert_eq!(locations, vec![Some((class.path, 12))]);
        assert_eq!(failed.expect("selector").names, ["p.ServiceTest#test"]);
        cases.first_mut().expect("test").name = "test{int}[2]".into();
        let (locations, failed) = map_results(&cases, &methods, false);
        assert_eq!(
            locations
                .first()
                .and_then(|location| location.as_ref())
                .map(|(_, line)| *line),
            Some(12)
        );
        assert_eq!(
            failed.expect("method fallback").names,
            ["p.ServiceTest#test"]
        );
        cases.first_mut().expect("test").name = "test*".into();
        assert!(map_results(&cases, &methods, false).1.is_none());
    }
}
