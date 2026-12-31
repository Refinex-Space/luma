use super::*;
use project::maven::test_run::TestStatus;

pub(super) struct TestBrowser {
    task: TestTask,
    rows: Arc<Vec<Row>>,
    targets: Vec<GradleTestTarget>,
    report: Option<Arc<GradleTestReport>>,
}

impl TestBrowser {
    pub(super) fn targets(task: TestTask, targets: Vec<GradleTestTarget>) -> Self {
        let rows = targets
            .iter()
            .enumerate()
            .map(|(index, target)| {
                let kind = if target.method().is_some() {
                    ui::t("Method")
                } else {
                    ui::t("Class")
                };
                Row {
                    section: Section::Tests,
                    module: None,
                    title: target.method().unwrap_or(target.class()).to_owned(),
                    subtitle: format!("{kind} · {}", target.class()).into(),
                    detail: format!(
                        "{} --tests {}\n{}",
                        task.task,
                        target.selector(),
                        target.path().display()
                    )
                    .into(),
                    target: Some(Target::Test(index)),
                    warning: false,
                }
            })
            .collect();
        Self {
            task,
            rows: Arc::new(rows),
            targets,
            report: None,
        }
    }

    pub(super) fn results(report: Arc<GradleTestReport>) -> Self {
        let rows = report
            .cases
            .iter()
            .enumerate()
            .map(|(index, case)| {
                let status = match case.status {
                    TestStatus::Passed => ui::t("Passed"),
                    TestStatus::Failed => ui::t("Failed"),
                    TestStatus::Error => ui::t("Error"),
                    TestStatus::Skipped => ui::t("Skipped"),
                };
                let line = case.line.map(|line| format!(":{line}")).unwrap_or_default();
                Row {
                    section: Section::Tests,
                    module: None,
                    title: case.name.clone(),
                    subtitle: format!("{status} · {} ms · {}", case.duration_ms, case.class).into(),
                    detail: format!(
                        "{} --tests {}\n{}{line}",
                        report.target.task().task,
                        report.target.selector(),
                        report.target.path().display()
                    )
                    .into(),
                    target: Some(Target::Case(index)),
                    warning: matches!(case.status, TestStatus::Error | TestStatus::Failed),
                }
            })
            .collect();
        Self {
            task: report.target.task().clone(),
            rows: Arc::new(rows),
            targets: Vec::new(),
            report: Some(report),
        }
    }
}

impl GradleView {
    pub(super) fn test_icon(&self, target: &Target, cx: &App) -> Option<(IconName, Color)> {
        match target {
            Target::Suite(_) => Some((IconName::ListTree, Color::Muted)),
            Target::Test(index) => {
                let target = self.tests.as_ref()?.targets.get(*index)?;
                Some((
                    if target.method().is_some() {
                        IconName::Code
                    } else {
                        IconName::FileCode
                    },
                    Color::Muted,
                ))
            }
            Target::Case(index) => {
                let report = self.tests.as_ref()?.report.as_ref()?;
                let current = report.current(self.project.read(cx), cx);
                Some(match report.cases.get(*index)?.status {
                    TestStatus::Passed => (
                        IconName::Check,
                        if current {
                            Color::Success
                        } else {
                            Color::Muted
                        },
                    ),
                    TestStatus::Skipped => (IconName::Dash, Color::Muted),
                    TestStatus::Failed | TestStatus::Error => (
                        IconName::XCircle,
                        if current { Color::Error } else { Color::Muted },
                    ),
                })
            }
            _ => None,
        }
    }

    pub(super) fn active_rows(&self) -> &Arc<Vec<Row>> {
        self.tests.as_ref().map_or(&self.rows, |tests| &tests.rows)
    }

    pub(super) fn show_tests(
        &mut self,
        page: TestBrowser,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.tests = Some(page);
        self.clear_search(window, cx);
        self.focus.focus(window, cx);
        self.filter(cx);
    }

    pub(super) fn discover_tests(
        &mut self,
        task: TestTask,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(model) = self.current(cx).cloned() else {
            return;
        };
        let targets = self.project.update(cx, |project, cx| {
            project.gradle_test_targets(model.clone(), task.clone(), cx)
        });
        self.start(
            Operation::Preparing,
            async move {
                Ok(Outcome::Tests(
                    model,
                    TestBrowser::targets(task, targets.await?),
                ))
            },
            window,
            cx,
        );
    }

    pub(super) fn selected_test(&self) -> Option<GradleTestTarget> {
        let page = self.tests.as_ref()?;
        match self.target()? {
            Target::Test(index) => page.targets.get(*index).cloned(),
            Target::Case(index) => page.report.as_ref()?.retry(*index),
            _ => None,
        }
    }

    pub(super) fn confirm_test(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(target) = self.selected_test() else {
            return;
        };
        let Some(model) = self.current(cx).filter(|model| target.belongs_to(model)) else {
            return;
        };
        let detail = format!(
            "{} --offline --no-build-cache --rerun-tasks {} --tests {}\n{} · {}\n{}\n{}\n\n{}",
            model.executable.display(),
            target.task().task,
            target.selector(),
            ui::t("Source sets"),
            target.task().source_set,
            target.path().display(),
            model.root.display(),
            ui::t(
                "This task and its dependencies can run project code and modify files. Gradle uses --offline, but the Wrapper may download Gradle."
            )
        );
        self.confirm(
            Approval::Test(target),
            ui::t("Run Gradle tests?"),
            detail,
            window,
            cx,
        );
    }

    pub(super) fn execute_test(
        &mut self,
        target: GradleTestTarget,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(model) = self
            .current(cx)
            .filter(|model| target.belongs_to(model))
            .cloned()
        else {
            return self.invalidate(cx);
        };
        if self.searching.is_some()
            || !self.selected_test().is_some_and(|current| {
                current.task() == target.task()
                    && current.path() == target.path()
                    && current.selector() == target.selector()
            })
        {
            return self.invalidate(cx);
        }
        let result = self
            .project
            .update(cx, |project, cx| project.run_gradle_test(target, cx));
        self.start(
            Operation::Running,
            async move { Ok(Outcome::Tests(model, TestBrowser::results(result.await?))) },
            window,
            cx,
        );
    }

    pub(super) fn open_test(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(report) = self.tests.as_ref().and_then(|page| page.report.clone()) else {
            return;
        };
        let request = self.project.update(cx, |project, cx| {
            project.open_gradle_test_case(report, index, cx)
        });
        self.start(
            Operation::Opening,
            async move { request.await.map(Outcome::Opened) },
            window,
            cx,
        );
    }

    pub(super) fn tests_back(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(page) = &self.tests
            && page.report.is_some()
        {
            self.discover_tests(page.task.clone(), window, cx);
        } else {
            self.clear_search(window, cx);
            self.choose(Section::Tests, window, cx);
        }
    }

    pub(super) fn test_bar(&self, cx: &Context<Self>) -> Option<Div> {
        let page = self.tests.as_ref()?;
        let retry = page.report.is_some() && self.selected_test().is_some();
        let mut bar = h_flex()
            .w_full()
            .min_w_0()
            .flex_none()
            .px_2()
            .py_1()
            .gap_1()
            .child(
                icon_button("gradle-tests-back", IconName::ArrowLeft, ui::t("Back"))
                    .on_click(cx.listener(|view, _, window, cx| view.tests_back(window, cx))),
            )
            .child(
                div().min_w_0().flex_1().child(
                    Label::new(format!("{} · {}", page.task.task, page.task.source_set))
                        .size(LabelSize::Small)
                        .truncate_middle(),
                ),
            );
        if let Some(report) = &page.report {
            let (label, color) = super::super::java::test_status(
                report.outcome,
                report.current(self.project.read(cx), cx),
            );
            bar = bar
                .child(Label::new(label).size(LabelSize::Small).color(color))
                .when(retry && !self.compact, |bar| {
                    bar.child(
                        Button::new("gradle-test-retry", ui::t("Rerun failed test"))
                            .start_icon(Icon::new(IconName::RotateCw).size(IconSize::Small))
                            .tab_index(0_isize)
                            .label_size(LabelSize::Small)
                            .on_click(
                                cx.listener(|view, _, window, cx| view.confirm_test(window, cx)),
                            ),
                    )
                })
                .when(retry && self.compact, |bar| {
                    bar.child(
                        icon_button(
                            "gradle-test-retry",
                            IconName::RotateCw,
                            ui::t("Rerun failed test"),
                        )
                        .on_click(cx.listener(|view, _, window, cx| view.confirm_test(window, cx))),
                    )
                });
        }
        Some(bar)
    }
}
