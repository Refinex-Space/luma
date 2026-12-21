use super::*;
use crate::maven::{
    MavenStore,
    test_run::{TestReport, TestRequest, TestStatus},
};
use futures::FutureExt as _;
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
    pub module: String,
    pub label: String,
    pub spec: TestSpec,
    pub report: TestReport,
    pub failed: Option<TestSpec>,
    pub locations: Vec<Option<(PathBuf, u32)>>,
}

#[derive(Default)]
pub(crate) struct Runs {
    current: TestState,
    pub(super) owner: Option<(WeakEntity<MavenStore>, u64)>,
    generation: u64,
}

impl Project {
    pub fn java_tests(&self) -> &TestState {
        &self.java_runs.current
    }
    pub fn cancel_java_tests(&mut self, cx: &mut Context<Self>) {
        if let Some((maven, id)) = &self.java_runs.owner
            && let Some(maven) = maven.upgrade()
        {
            let id = *id;
            cx.defer(move |cx| maven.update(cx, |maven, cx| maven.cancel_java_tests(id, cx)));
        }
    }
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

impl JavaCatalog {
    pub fn run(
        &self,
        module: String,
        spec: TestSpec,
        label: String,
        cx: &mut App,
    ) -> Task<Result<()>> {
        let catalog = self.clone();
        cx.spawn(async move |cx| {
            catalog.start(module, spec, label, false, cx).await?;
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
        let binding = &self.binding;
        binding.server(cx)?;
        let selectors = self.selectors(&module, &spec, cx).await?;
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
        let java = binding.runtime(&module, &label, cx).await?;
        let request = TestRequest {
            module: owner.directory.clone(),
            selectors,
            integration: spec.integration,
            java: java.clone(),
            debug_port: debug.then_some(0),
        };
        let maven = binding.project.update(cx, |project, cx| {
            binding.check(project, cx)?;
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
        let run = maven.update(cx, |store, cx| store.run_java_tests(request, cx))?;
        let id = run.id;
        let generation = binding.project.update(cx, |project, cx| {
            project.java_runs.generation += 1;
            project.java_runs.owner = Some((maven.downgrade(), id));
            project.java_runs.current = TestState::Running {
                tree: binding.tree,
                label: label.clone(),
            };
            cx.notify();
            project.java_runs.generation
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
                let report = result.context("Java test run ended before publication")??;
                catalog.binding.server(cx)?;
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
                catalog.binding.server(cx)?;
                let (locations, failed) = map_results(&report, &methods, spec.integration);
                anyhow::Ok(Arc::new(JavaTestResult {
                    tree: catalog.tree,
                    revision: catalog.revision,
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
    report: &TestReport,
    methods: &BTreeMap<String, (TestClass, Vec<TestMethod>)>,
    integration: bool,
) -> (Locations, Option<TestSpec>) {
    let mut names = BTreeSet::new();
    let mut complete = true;
    let mut locations = Vec::with_capacity(report.cases.len());
    for case in &report.cases {
        let source = methods.get(&case.class);
        let method = source.and_then(|(_, methods)| {
            let name = case.name.split(['(', '[']).next()?;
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
    use crate::maven::test_run::TestCase;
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
        let mut report = TestReport {
            success: false,
            error: None,
            cases: vec![TestCase {
                class: class.class,
                name: "test(String)[1]".into(),
                status: TestStatus::Failed,
                line: Some(12),
                duration_ms: 5,
                message: None,
            }],
        };
        let (locations, failed) = map_results(&report, &methods, false);
        assert_eq!(locations, vec![Some((class.path, 12))]);
        assert_eq!(failed.expect("selector").names, ["p.ServiceTest#test"]);
        report.cases.first_mut().expect("test").name = "test*".into();
        assert!(map_results(&report, &methods, false).1.is_none());
    }
}
