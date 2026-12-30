use super::*;
use ui::{ButtonLike, DecoratedIcon, IconDecoration, IconDecorationKind};

fn maven_selection(spec: &TestSpec) -> String {
    let runner = if spec.integration {
        "Failsafe"
    } else {
        "Surefire"
    };
    let action = match spec.scope {
        TestScope::Method => ui::t("Rerun method"),
        TestScope::Failed if spec.names.len() == 1 => ui::t("Rerun method"),
        TestScope::Failed => {
            return format!(
                "{} ({}) · {runner}",
                ui::t("Rerun methods"),
                spec.names.len()
            );
        }
        TestScope::Class => ui::t("Rerun class"),
        TestScope::Package => ui::t("Rerun package"),
        TestScope::Module => ui::t("Rerun module"),
    };
    format!("{action} · {runner}")
}

fn failed_selection(spec: &TestSpec, invocations: Option<usize>) -> (String, &'static str) {
    if let Some(count) = invocations {
        return (
            format!(
                "{} ({count}) · JUnit Platform",
                ui::t("Rerun failed invocations")
            ),
            ui::t(
                "Compile with Maven and run only the failed JUnit invocations. Surefire JVM options do not apply.",
            ),
        );
    }
    let runner = if spec.integration {
        "Failsafe"
    } else {
        "Surefire"
    };
    (
        format!(
            "{} ({}) · {runner}",
            ui::t("Rerun failed methods"),
            spec.names.len()
        ),
        ui::t(
            "Individual invocations are unavailable. Maven will repeat every invocation of the failed methods.",
        ),
    )
}

impl JavaWorkspace {
    pub(super) fn result_actions(
        &self,
        bar: gpui::Div,
        busy: bool,
        cx: &Context<Self>,
    ) -> gpui::Div {
        bar.when_some(self.data.result.as_deref(), |bar, result| {
            let enabled = !busy && result.is_current(self.project.read(cx), cx);
            let failed = result.failed_selection().map(|(spec, _)| spec);
            let count = result.report.failed_invocation_count();
            let duplicate =
                failed.is_some_and(|spec| count.is_none() && spec.names == result.spec.names);
            bar.when(!duplicate, |bar| {
                let description =
                    ui::t("Repeat the full Maven selection, including previously passing tests.");
                bar.child(
                    Button::new("java-rerun", maven_selection(&result.spec))
                        .start_icon(Icon::new(IconName::Rerun).size(IconSize::Small).color(
                            if enabled {
                                Color::Success
                            } else {
                                Color::Disabled
                            },
                        ))
                        .aria_description(description)
                        .tooltip(Tooltip::for_action_title(description, &RerunJavaTests))
                        .tab_index(0_isize)
                        .disabled(!enabled)
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.rerun(TestRerun::Selection, window, cx)
                        })),
                )
            })
            .when_some(failed, |bar, spec| {
                let (label, description) = failed_selection(spec, count);
                let mark = IconDecoration::new(
                    IconDecorationKind::X,
                    cx.theme().colors().editor_background,
                    cx,
                )
                .color(if enabled {
                    cx.theme().status().error
                } else {
                    cx.theme().colors().icon_disabled
                })
                .position(gpui::point(px(-2.), px(5.)));
                bar.child(
                    ButtonLike::new("java-rerun-failed")
                        .child(DecoratedIcon::new(
                            Icon::new(IconName::PlayFilled).size(IconSize::Small).color(
                                if enabled {
                                    Color::Success
                                } else {
                                    Color::Disabled
                                },
                            ),
                            Some(mark),
                        ))
                        .child(Label::new(label.clone()).color(if enabled {
                            Color::Default
                        } else {
                            Color::Disabled
                        }))
                        .aria_label(label)
                        .aria_description(description)
                        .tooltip(Tooltip::text(description))
                        .tab_index(0_isize)
                        .disabled(!enabled)
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.rerun(TestRerun::Failed, window, cx)
                        })),
                )
            })
        })
        .when(self.can_filter_results(), |bar| {
            let label = if self.data.show_all {
                ui::t("Show only failed tests")
            } else {
                ui::t("Show all tests")
            };
            bar.child(
                IconButton::new("java-filter-failed", IconName::FilterFunnel)
                    .aria_label(label)
                    .tooltip(Tooltip::text(label))
                    .toggle_state(!self.data.show_all)
                    .tab_index(0_isize)
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.toggle_failed(window, cx);
                    })),
            )
        })
        .child(
            IconButton::new("java-show-build", IconName::MavenBuild)
                .aria_label(ui::t("Maven build"))
                .tooltip(Tooltip::for_action_title(
                    ui::t("Maven build"),
                    &tasks_ui::ToggleBuildPanel,
                ))
                .tab_index(0_isize)
                .on_click(|_, window, cx| {
                    window.dispatch_action(Box::new(tasks_ui::ToggleBuildPanel), cx)
                }),
        )
    }

    pub(super) fn can_filter_results(&self) -> bool {
        let failed = self.data.summary.failures.len();
        failed > 0
            && self
                .data
                .result
                .as_ref()
                .is_some_and(|result| result.report.cases.len() > failed)
    }

    pub(super) fn toggle_failed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.view != View::Results || !self.can_filter_results() {
            return;
        }
        self.data.show_all = !self.data.show_all;
        self.rebuild();
        if !matches!(self.data.rows.get(self.cursor), Some(Node::Case(_))) {
            self.select_first_failure();
        }
        self.focus.focus(window, cx);
        cx.notify();
    }

    pub(super) fn select_first_failure(&mut self) {
        let summary = &self.data.summary;
        let target = summary
            .first_error
            .or_else(|| summary.failures.first().copied())
            .or_else(|| {
                self.data
                    .result
                    .as_ref()
                    .filter(|result| result.report.cases.len() == 1)
                    .map(|_| 0)
            });
        if let Some(target) = target
            && let Some(index) = self
                .data
                .rows
                .iter()
                .position(|node| *node == Node::Case(target))
        {
            self.select(index);
        }
    }

    pub(super) fn test_summary(&self, result: &JavaTestResult) -> impl IntoElement {
        let summary = &self.data.summary;
        let total = result.report.cases.len();
        let failed = summary.failures.len();
        let passed = total - failed - summary.skipped;
        let target = if result.report.is_invocation_run() {
            format!(
                "JUnit Platform · {} ({total}) · {}",
                ui::t("Test invocations"),
                result.module
            )
        } else if result.spec.scope == TestScope::Failed {
            format!(
                "{} · {} ({}) · {}",
                if result.spec.integration {
                    "Failsafe"
                } else {
                    "Surefire"
                },
                ui::t("Methods"),
                result.spec.names.len(),
                result.module
            )
        } else {
            result.label.clone()
        };
        let target = format!("JDK {} · {target}", result.jdk_major());
        let counts = [
            (failed, ui::t("Failed"), Color::Error),
            (passed, ui::t("Passed"), Color::Success),
            (summary.skipped, ui::t("Skipped"), Color::Warning),
        ];
        h_flex()
            .id("java-test-results-summary")
            .w_full()
            .min_w_0()
            .flex_shrink_0()
            .px_3()
            .py_2()
            .gap_2()
            .children(counts.into_iter().filter(|(count, _, _)| *count > 0).map(
                |(count, label, color)| {
                    let label = if summary.skipped == total {
                        format!("{} ({total})", ui::t("All tests skipped"))
                    } else {
                        format!("{count} {label}")
                    };
                    div()
                        .flex_shrink_0()
                        .child(Label::new(label).size(LabelSize::Small).color(color))
                },
            ))
            .child(
                div().flex_1().min_w_0().child(
                    Label::new(target.clone())
                        .size(LabelSize::Small)
                        .color(Color::Muted)
                        .truncate(),
                ),
            )
            .tooltip(Tooltip::text(target))
    }

    pub(super) fn with_test_details(
        &self,
        list: gpui::UniformList,
        cx: &Context<Self>,
    ) -> AnyElement {
        let Some((case, location)) = self.selected_case() else {
            return list.into_any_element();
        };
        let (icon, label, color) = match case.status {
            TestStatus::Passed => (IconName::Check, ui::t("Passed"), Color::Success),
            TestStatus::Skipped => (IconName::Dash, ui::t("Skipped"), Color::Warning),
            TestStatus::Failed => (IconName::XCircle, ui::t("Failed"), Color::Error),
            TestStatus::Error => (IconName::Warning, ui::t("Error"), Color::Error),
        };
        let current = self
            .data
            .result
            .as_ref()
            .is_some_and(|result| result.is_current(self.project.read(cx), cx));
        let color = if current { color } else { Color::Muted };
        let title = format!("{}#{}", case.class, case_title(case));
        let border = cx.theme().colors().border_variant;
        let details = v_flex()
            .min_w_0()
            .min_h_0()
            .bg(cx.theme().colors().editor_background)
            .child(
                h_flex()
                    .px_2()
                    .py_1()
                    .w_full()
                    .min_w_0()
                    .flex_shrink_0()
                    .gap_1()
                    .child(Icon::new(icon).size(IconSize::Small).color(color))
                    .child(Label::new(label).size(LabelSize::Small).color(color))
                    .child(
                        Label::new(format!("{} ms", case.duration_ms))
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                    )
                    .child(div().flex_1())
                    .when_some(location, |row, (path, line)| {
                        let file = path.file_name().unwrap_or_default().to_string_lossy();
                        let source = format!("{file}:{line}");
                        row.child(
                            Button::new("java-result-source", source)
                                .label_size(LabelSize::Small)
                                .color(Color::Accent)
                                .tab_index(0_isize)
                                .disabled(!current)
                                .tooltip(Tooltip::text(ui::t("Open source")))
                                .on_click(
                                    cx.listener(|this, _, window, cx| this.open_source(window, cx)),
                                ),
                        )
                    }),
            )
            .child(
                v_flex()
                    .id("java-result-details")
                    .min_h_0()
                    .min_w_0()
                    .flex_1()
                    .w_full()
                    .overflow_scroll()
                    .px_3()
                    .pb_2()
                    .pt_1()
                    .gap_1()
                    .child(Label::new(title).buffer_font(cx).size(LabelSize::Small))
                    .when_some(case.message.clone(), |view, message| {
                        view.child(
                            Label::new(message)
                                .buffer_font(cx)
                                .size(LabelSize::Small)
                                .color(color),
                        )
                    }),
            );
        div()
            .flex_1()
            .w_full()
            .min_h_0()
            .min_w_0()
            .child(gpui::container_query(move |bounds, _, _| {
                let split = bounds.width >= px(700.);
                if !split && bounds.height < px(148.) {
                    return list.into_any_element();
                }
                div()
                    .size_full()
                    .flex()
                    .when(!split, |body| body.flex_col())
                    .child(div().flex_1().min_h_0().min_w_0().child(list.size_full()))
                    .child(
                        details
                            .flex_shrink_0()
                            .border_color(border)
                            .when(split, |view| {
                                view.h_full().w(gpui::relative(0.53)).border_l_1()
                            })
                            .when(!split, |view| {
                                view.w_full()
                                    .h((bounds.height * 0.45).min(px(155.)))
                                    .border_t_1()
                            }),
                    )
                    .into_any_element()
            }))
            .into_any_element()
    }

    fn selected_case(&self) -> Option<(&TestCase, Option<(PathBuf, u32)>)> {
        let node = self.data.rows.get(self.cursor)?;
        let Node::Case(index) = node else { return None };
        let case = self.data.result.as_ref()?.report.cases.get(*index)?;
        Some((case, self.location(node)))
    }
}

pub(super) fn case_title(case: &TestCase) -> String {
    if let Some((method, suffix)) = case.name.split_once('{')
        && let Some((parameters, invocation)) = suffix.split_once('}')
        && (invocation.is_empty() || invocation.starts_with('[') && invocation.ends_with(']'))
    {
        let gap = if invocation.is_empty() { "" } else { " " };
        return format!("{method}({parameters}){gap}{invocation}");
    }
    case.name.clone()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn java_test_rerun_controls_name_the_runner_and_actual_scope() {
        let mut spec = TestSpec {
            scope: TestScope::Failed,
            names: vec!["app.InvoiceTest#submit".into()],
            integration: false,
        };
        let (label, detail) = failed_selection(&spec, Some(2));
        assert!(label.contains("(2)") && label.contains("JUnit Platform"));
        assert!(detail.contains("Maven") && detail.contains("Surefire"));
        assert_eq!(
            maven_selection(&spec),
            format!("{} · Surefire", ui::t("Rerun method"))
        );
        spec.integration = true;
        spec.names.push("app.InvoiceTest#check".into());
        let (label, detail) = failed_selection(&spec, None);
        assert!(label.contains("(2)") && label.contains("Failsafe"));
        assert!(detail.contains("Maven"));
        assert!(maven_selection(&spec).contains("(2) · Failsafe"));
        spec.scope = TestScope::Class;
        assert_eq!(
            maven_selection(&spec),
            format!("{} · Failsafe", ui::t("Rerun class"))
        );
    }
}
