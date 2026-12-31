use super::*;
use debugger_ui::java::{
    RerunFailedJavaTests, RunJavaTests, ShowJavaTests, ToggleFailedJavaTests, selected_test,
};
use project::{
    debugger::java::{JavaTestResult, TestScope, TestState},
    maven::{MavenStatus, test_run::TestOutcome},
};

const FILE: &str = "library/src/test/java/sample/invoice/InvoiceTest.java";
const CLASS: &str = "sample.invoice.InvoiceTest";

impl Scene<'_> {
    fn wait_for_run(&self, cx: &VisualTestAppContext) -> Result<()> {
        spring::wait_for(cx, 18, "Java test launch", |cx| {
            let workspace = self.workspace.read(cx);
            selected_test(workspace, cx)?;
            match workspace.project().read(cx).java_tests() {
                TestState::Running { tree, .. } if *tree == self.tree => Ok(Some(())),
                TestState::Failed { message, .. } => anyhow::bail!("{message}"),
                _ => Ok(None),
            }
        })
    }

    fn test_result(
        &self,
        expected: TestOutcome,
        precise: bool,
        count: usize,
        cx: &VisualTestAppContext,
    ) -> Result<Arc<JavaTestResult>> {
        spring::wait_for(cx, 55, "Java test results", |cx| {
            let project = self.workspace.read(cx).project().read(cx);
            match project.java_tests() {
                TestState::Finished(result) => {
                    ensure!(
                        result.tree == self.tree
                            && result.module == "library-complete"
                            && result.is_current(project, cx),
                        "Wrong test module or revision"
                    );
                    ensure!(
                        result.report.outcome() == expected
                            && result.report.is_invocation_run() == precise
                            && result.report.cases.len() == count,
                        "Unexpected result: {:?}, invocation {}, cases {}",
                        result.report.outcome(),
                        result.report.is_invocation_run(),
                        result.report.cases.len()
                    );
                    Ok(Some(result.clone()))
                }
                TestState::Failed { message, .. } => anyhow::bail!("{message}"),
                TestState::Running { .. } => Ok(None),
                TestState::Idle => anyhow::bail!("Test results disappeared"),
            }
        })
    }

    fn failure_source(&self, file: &Path, name: &str, cx: &mut VisualTestAppContext) -> Result<()> {
        let tab = cx
            .read(|cx| self.workspace.read(cx).active_item(cx))
            .context("Test results tab")?;
        self.keys("enter", cx);
        spring::wait_for(cx, 10, "failure line", |cx| {
            Ok(spring::selected(
                self.workspace.read(cx),
                file,
                lsp::Position::new(46, 0),
                "",
                cx,
            ))
        })?;
        self.capture(name, cx)?;
        ensure!(self.handle.update(cx, |_, window, cx| {
            self.workspace.update(cx, |workspace, cx| {
                workspace.activate_item(tab.as_ref(), true, true, window, cx)
            })
        })?);
        cx.run_until_parked();
        Ok(())
    }

    pub(super) fn junit(&self, root: &Path, cx: &mut VisualTestAppContext) -> Result<()> {
        let file = root.join(FILE);
        ensure!(
            file.canonicalize()? == file
                && fs::read(&file)?
                    == include_bytes!(
                        "../../../../project/src/debugger/java/fixtures/tests/InvoiceTest.java"
                    )
        );
        let maven = cx.update(|cx| {
            self.workspace
                .read(cx)
                .project()
                .clone()
                .update(cx, |project, cx| project.maven(cx))
        });
        spring::wait_for(cx, 10, "Maven discovery", |cx| {
            Ok(maven.read(cx).get(root).map(|_| ()))
        })?;
        cx.update(|cx| maven.update(cx, |store, cx| store.sync(root, cx)));
        spring::wait_for(cx, 55, "Maven sync", |cx| {
            let store = maven.read(cx);
            if store.running().is_some() {
                return Ok(None);
            }
            let status = &store.get(root).context("Missing Maven reactor")?.status;
            ensure!(*status == MavenStatus::Ready, "Maven sync: {status:?}");
            Ok(Some(()))
        })?;
        self.open_path(file.clone(), cx)?;
        cx.dispatch_action(self.handle.into(), ShowJavaTests);
        spring::wait_for(cx, 24, "InvoiceTest discovery", |cx| {
            Ok(selected_test(self.workspace.read(cx), cx)?
                .filter(|spec| spec.scope == TestScope::Class && spec.names == [CLASS]))
        })?;
        self.keys("left right down", cx);
        let selected = |method: &str, cx: &App| -> Result<bool> {
            Ok(
                selected_test(self.workspace.read(cx), cx)?.is_some_and(|spec| {
                    spec.scope == TestScope::Method
                        && spec.names == [format!("{CLASS}#{method}")]
                        && !spec.integration
                }),
            )
        };
        ensure!(
            cx.read(|cx| selected("submit", cx))?,
            "Wrong parameterized method"
        );
        self.capture("01-selected", cx)?;
        cx.dispatch_action(self.handle.into(), RunJavaTests);
        self.wait_for_run(cx)?;
        self.capture("02-running", cx)?;
        let initial = self.test_result(TestOutcome::Failed, false, 3, cx)?;
        let target = root.join("library/target");
        let records = target.join("luma-invocations.txt");
        ensure!(records.canonicalize()? == records);
        let calls = || fs::read_to_string(&records);
        ensure!(
            calls()? == "17@21\n42@21\n64@21\n"
                && initial.report.failed_invocation_count() == Some(1)
                && initial.locations.get(1) == Some(&Some((file.clone(), 47))),
            "Expected one failed case with the module's JDK"
        );
        ensure!(cx.read(|cx| {
            maven
                .read(cx)
                .get(root)
                .is_some_and(|entry| entry.status == MavenStatus::Tested(TestOutcome::Failed))
        }));
        self.capture("03-failure", cx)?;
        cx.dispatch_action(self.handle.into(), ToggleFailedJavaTests);
        self.keys("end", cx);
        self.capture("03a-all", cx)?;
        cx.dispatch_action(self.handle.into(), ToggleFailedJavaTests);
        self.keys("end", cx);
        self.capture("03b-filtered", cx)?;
        self.failure_source(&file, "03c-filtered-source", cx)?;
        cx.dispatch_action(self.handle.into(), RerunFailedJavaTests);
        self.wait_for_run(cx)?;
        self.capture("04-retrying", cx)?;
        let repeated = self.test_result(TestOutcome::Failed, true, 1, cx)?;
        ensure!(
            repeated.locations.first() == initial.locations.get(1)
                && calls()? == "17@21\n42@21\n64@21\n42@21\n"
        );
        ensure!(
            repeated
                .report
                .cases
                .first()
                .and_then(|case| case.message.as_deref())
                == Some("org.opentest4j.AssertionFailedError")
        );
        self.capture("05-single-failure", cx)?;
        self.failure_source(&file, "06-failure-source", cx)?;
        ensure!(target.canonicalize()? == target);
        fs::File::create_new(target.join("luma-accept-42"))?;
        cx.dispatch_action(self.handle.into(), RerunFailedJavaTests);
        self.wait_for_run(cx)?;
        let one = self.test_result(TestOutcome::Passed, true, 1, cx)?;
        ensure!(
            one.failed_selection().is_none() && calls()? == "17@21\n42@21\n64@21\n42@21\n42@21\n"
        );
        self.capture("07-single-pass", cx)?;
        self.keys(
            if ui::is_chinese() {
                "cmd-r"
            } else {
                "alt-shift-r"
            },
            cx,
        );
        self.wait_for_run(cx)?;
        self.test_result(TestOutcome::Passed, false, 3, cx)?;
        let all = "17@21\n42@21\n64@21\n42@21\n42@21\n17@21\n42@21\n64@21\n";
        ensure!(calls()? == all);
        self.capture("08-method-pass", cx)?;
        cx.dispatch_action(self.handle.into(), ShowJavaTests);
        cx.run_until_parked();
        ensure!(
            cx.read(|cx| selected("submit", cx))?,
            "Lost method selection"
        );
        self.keys("down", cx);
        ensure!(cx.read(|cx| selected("unavailable", cx))?);
        cx.dispatch_action(self.handle.into(), RunJavaTests);
        self.wait_for_run(cx)?;
        self.test_result(TestOutcome::AllSkipped, false, 1, cx)?;
        ensure!(calls()? == all);
        ensure!(cx.read(|cx| {
            maven
                .read(cx)
                .get(root)
                .is_some_and(|entry| entry.status == MavenStatus::Tested(TestOutcome::AllSkipped))
        }));
        self.capture("09-all-skipped", cx)?;
        Ok(())
    }
}
