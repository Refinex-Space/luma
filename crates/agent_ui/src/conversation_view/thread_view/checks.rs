use super::*;
use project::ProjectItem;
use project::maven::test_run::{TestReport, TestStatus};
use project::trusted_worktrees::TrustedWorktrees;
use std::process::{Command, Stdio};
use terminal::TaskStatus;
use terminal_view::{TerminalView, terminal_panel::TerminalPanel};
use text::ToPoint as _;

fn workspace_test_summary(report: &TestReport) -> String {
    let mut passed = 0;
    let mut failed = 0;
    let mut skipped = 0;
    for case in &report.cases {
        match case.status {
            TestStatus::Passed => passed += 1,
            TestStatus::Failed | TestStatus::Error => failed += 1,
            TestStatus::Skipped => skipped += 1,
        }
    }
    let counts = if report.cases.is_empty() {
        ui::t("No test report").to_owned()
    } else {
        format!(
            "{} {passed} · {} {failed} · {} {skipped}",
            ui::t("Passed"),
            ui::t("Failed"),
            ui::t("Skipped")
        )
    };
    let state = if report.error.is_some() || !report.success || failed > 0 {
        ui::t("Failed")
    } else {
        ui::t("Reported tests")
    };
    format!("IDE · Java · {state}\n{counts}")
}

#[derive(Default)]
pub(super) struct Checks {
    pub(super) visible: Option<PromptLocalCommand>,
    baseline: Option<HashSet<ProjectPath>>,
    inputs: Vec<Entity<Editor>>,
    watches: Vec<Subscription>,
    generation: u64,
    selected_step: Option<usize>,
    task: Option<Task<()>>,
    result: Option<CheckResult>,
}

#[derive(PartialEq)]
struct Revision {
    trees: Vec<(gpui::EntityId, usize)>,
    documents: HashMap<gpui::EntityId, clock::Global>,
}

impl Revision {
    fn capture(project: &Project, cx: &App) -> Self {
        Self {
            trees: project
                .visible_worktrees(cx)
                .map(|tree| (tree.entity_id(), tree.read(cx).scan_id()))
                .collect(),
            documents: project
                .opened_buffers(cx)
                .into_iter()
                .filter(|buffer| buffer.read(cx).file().is_some())
                .map(|buffer| (buffer.entity_id(), buffer.read(cx).version()))
                .collect(),
        }
    }
}

struct CheckResult {
    revision: Revision,
    step: Option<(String, String)>,
    generation: u64,
    summary: String,
    image: Option<PathBuf>,
}

impl CheckResult {
    fn belongs_to(
        &self,
        batch_id: &str,
        worker_session_id: &str,
        generation: u64,
        revision: &Revision,
    ) -> bool {
        self.step
            .as_ref()
            .is_some_and(|(batch, worker)| batch == batch_id && worker == worker_session_id)
            && self.generation == generation
            && &self.revision == revision
            && self.image.as_ref().is_some_and(|image| image.is_file())
    }
}

#[derive(Debug)]
struct BrowserCheck {
    address: String,
    selector: String,
    expected: String,
}

impl BrowserCheck {
    fn from_fields(input: &[String]) -> Option<Self> {
        let [url, selector, expected] = input else {
            return None;
        };
        if input
            .iter()
            .any(|s| s.len() > 2048 || s.chars().any(char::is_control))
        {
            return None;
        }
        let url = url::Url::parse(url.trim()).ok()?;
        let selector = selector.trim();
        let expected = expected.trim();
        if url.scheme() != "http"
            || !matches!(url.host_str(), Some("127.0.0.1" | "localhost" | "[::1]"))
            || url.port().is_none_or(|port| port < 1024)
            || !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
            || expected.is_empty()
        {
            return None;
        }
        Some(Self {
            address: url.to_string(),
            selector: selector.into(),
            expected: expected.into(),
        })
    }

    async fn run(self) -> Result<PathBuf, &'static str> {
        use futures::AsyncWriteExt as _;
        let directory = paths::temp_dir().join("agent-checks");
        let unavailable =
            ui::t("Browser check unavailable. Install Node.js and Chrome or Chromium.");
        let failure = ui::t("The local page did not load.");
        std::fs::create_dir_all(&directory).map_err(|_| unavailable)?;
        let image = directory.join(format!("{}.png", uuid::Uuid::new_v4()));
        let input = serde_json::to_vec(&(&self.address, &self.selector, &self.expected, &image))
            .map_err(|_| failure)?;
        let mut command = Command::new("node");
        command.env_clear().current_dir(&directory);
        for key in [
            "PATH",
            "HOME",
            "TMPDIR",
            "TEMP",
            "TMP",
            "SystemRoot",
            "ProgramFiles",
            "ProgramFiles(x86)",
            "USERPROFILE",
            "LOCALAPPDATA",
            "LANG",
        ] {
            if let Some(value) = std::env::var_os(key) {
                command.env(key, value);
            }
        }
        command.args(["-e", include_str!("browser_check.cjs")]);
        let mut process =
            util::process::Child::spawn(command, Stdio::piped(), Stdio::null(), Stdio::null())
                .map_err(|_| unavailable)?;
        let mut pipe = process.stdin.take().ok_or(failure)?;
        pipe.write_all(&input).await.map_err(|_| failure)?;
        drop(pipe);
        let code = process.status().await.ok().and_then(|status| status.code());
        match code {
            Some(0) if image.is_file() => Ok(image),
            Some(3) => Err(unavailable),
            Some(5) => Err(ui::t("Blocked a redirect or an unexpected request.")),
            Some(6) => Err(ui::t("The target is missing or obscured.")),
            Some(7) => Err(ui::t("Expected text was not visible.")),
            Some(9) => Err(ui::t("Browser check timed out.")),
            _ => Err(failure),
        }
    }
}

impl ThreadView {
    pub(super) fn capture_check_baseline(&mut self, cx: &App) {
        if self.checks.baseline.is_some() || !self.thread.read(cx).entries().is_empty() {
            return;
        }
        let project = self.thread.read(cx).project().read(cx);
        let mut paths = HashSet::default();
        for repo in project.git_store().read(cx).repositories().values() {
            let repo = repo.read(cx);
            for entry in repo.cached_status() {
                if let Some(path) = repo.repo_path_to_project_path(&entry.repo_path, cx) {
                    paths.insert(path);
                }
            }
        }
        for buffer in project.opened_buffers(cx) {
            if buffer.read(cx).is_dirty()
                && let Some(path) = buffer.read(cx).project_path(cx)
            {
                paths.insert(path);
            }
        }
        self.checks.baseline = Some(paths);
    }

    pub(super) fn open_integration(&self, name: &str, window: &mut Window, cx: &mut Context<Self>) {
        if let Ok(action) = cx.build_action(name, None)
            && window.is_action_available(action.as_ref(), cx)
        {
            window.dispatch_action(action, cx);
        } else if let Some(workspace) = self.workspace.upgrade() {
            workspace.update(cx, |workspace, cx| {
                workspace.show_error(anyhow!("{}: {name}", ui::t("Unavailable")), cx)
            });
        }
    }

    pub(super) fn browser_available(&self, cx: &App) -> bool {
        let project = self.thread.read(cx).project().read(cx);
        project.is_local()
            && project.visible_worktrees(cx).next().is_some()
            && !TrustedWorktrees::has_restricted_worktrees(&project.worktree_store(), cx)
    }

    pub(super) fn toggle_checks(
        &mut self,
        command: PromptLocalCommand,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.details = None;
        self.checks.visible = (self.checks.visible != Some(command)).then_some(command);
        if self.checks.visible == Some(PromptLocalCommand::Verify) {
            if self.checks.inputs.is_empty() {
                for placeholder in [
                    "http://localhost:3000",
                    "#submit",
                    ui::t("Visible text after the check"),
                ] {
                    let editor = cx.new(|cx| {
                        let mut editor = Editor::single_line(window, cx);
                        editor.set_placeholder_text(placeholder, window, cx);
                        editor
                    });
                    self.checks
                        .watches
                        .push(cx.subscribe(&editor, |this, _, event, cx| {
                            if matches!(event, EditorEvent::Edited { .. }) {
                                this.checks.generation = this.checks.generation.wrapping_add(1);
                                this.checks.result = None;
                                cx.notify();
                            }
                        }));
                    self.checks.inputs.push(editor);
                }
            }
            if let Some(input) = self.checks.inputs.first() {
                input.focus_handle(cx).focus(window, cx);
            }
        }
        cx.notify();
    }

    fn review_targets(&self, cx: &App) -> Vec<(usize, (String, String))> {
        self.as_native_thread(cx)
            .and_then(|native| {
                let plan = native.read(cx).work_plan()?;
                Some(
                    (0..plan.steps.len())
                        .filter(|index| plan.step_state(*index) == agent::WorkStepState::Review)
                        .filter_map(|index| {
                            plan.step_execution(index).map(|(batch, session)| {
                                (index, (batch.to_owned(), session.to_owned()))
                            })
                        })
                        .collect(),
                )
            })
            .unwrap_or_default()
    }

    fn run_browser_check(&mut self, cx: &mut Context<Self>) {
        if self.checks.task.is_some() || !self.browser_available(cx) {
            return;
        }
        let generation = self.checks.generation;
        let input = self
            .checks
            .inputs
            .iter()
            .map(|entry| entry.read(cx).text(cx))
            .collect::<Vec<_>>();
        let revision = Revision::capture(self.thread.read(cx).project().read(cx), cx);
        let Some(check) = BrowserCheck::from_fields(&input) else {
            self.checks.result=Some(CheckResult {
                revision,step:None,generation,
                summary:ui::t("Use a local HTTP address with a port, a selector (optional) and expected text.").into(),
                image:None,
            });
            cx.notify();
            return;
        };
        let targets = self.review_targets(cx);
        let step = match targets.as_slice() {
            [] => None,
            [(_, target)] => Some(target.clone()),
            many => many
                .iter()
                .find(|(index, _)| Some(*index) == self.checks.selected_step)
                .map(|(_, target)| target.clone()),
        };
        self.checks.result = None;
        let run = uuid::Uuid::new_v4();
        let display = check.address.clone();
        self.checks.task = Some(cx.spawn(async move |this, cx| {
            let result = cx.background_spawn(check.run()).await;
            this.update(cx, |this, cx| {
                this.checks.task = None;
                if !this.browser_available(cx) || this.checks.generation != generation {
                    cx.notify();
                    return;
                }
                let (summary, image) = match result {
                    Ok(path) => (
                        format!(
                            "{} · {display} · {:08x}",
                            ui::t("Browser check passed"),
                            run.as_fields().0
                        ),
                        Some(path),
                    ),
                    Err(message) => (message.to_owned(), None),
                };
                this.checks.result = Some(CheckResult {
                    revision,
                    step,
                    generation,
                    summary,
                    image,
                });
                cx.notify();
            })
            .log_err();
        }));
        cx.notify();
    }

    pub(super) fn verification_evidence(
        &self,
        batch_id: &str,
        worker_session_id: &str,
        cx: &App,
    ) -> Option<String> {
        let result = self.checks.result.as_ref()?;
        if !self.browser_available(cx)
            || !result.belongs_to(
                batch_id,
                worker_session_id,
                self.checks.generation,
                &Revision::capture(self.thread.read(cx).project().read(cx), cx),
            )
        {
            return None;
        }
        Some(result.summary.clone())
    }

    fn workspace_java_run(&self, cx: &App) -> Option<Arc<project::debugger::java::JavaTestResult>> {
        use project::{debugger::java::TestState, java_project::JavaImportStatus};
        let thread = self.thread.read(cx);
        let [root] = thread.work_dirs()?.paths() else {
            return None;
        };
        let project = thread.project().read(cx);
        if !project.is_local()
            || TrustedWorktrees::has_restricted_worktrees(&project.worktree_store(), cx)
        {
            return None;
        }
        let TestState::Finished(run) = project.java_tests() else {
            return None;
        };
        let tree = project.worktree_for_id(run.tree, cx)?;
        let import = project.java_project(run.tree)?;
        if tree.read(cx).abs_path().as_ref() != root.as_path()
            || import.status() != &JavaImportStatus::Ready
            || import.snapshot()?.revision != run.revision
        {
            return None;
        }
        Some(run.clone())
    }

    fn failed_test_target(
        &self,
        cx: &App,
    ) -> Option<(Arc<project::debugger::java::JavaTestResult>, PathBuf, u32)> {
        use project::maven::test_run::TestStatus;
        let run = self.workspace_java_run(cx)?;
        let (path, line) =
            run.report
                .cases
                .iter()
                .zip(&run.locations)
                .find_map(|(case, location)| {
                    if !matches!(case.status, TestStatus::Failed | TestStatus::Error) {
                        return None;
                    }
                    let (file, line) = location.as_ref()?;
                    let (_, path) = self.timeline_target(file, cx)?;
                    Some((path, *line))
                })?;
        Some((run, path, line))
    }

    fn check_summary(&self, command: PromptLocalCommand, cx: &App) -> Option<String> {
        let thread = self.thread.read(cx);
        let project = thread.project().read(cx);
        match command {
            PromptLocalCommand::Review => {
                let changed = thread
                    .action_log()
                    .read(cx)
                    .changed_buffers(cx)
                    .filter_map(|(buffer, _)| buffer.read(cx).project_path(cx))
                    .collect::<Vec<_>>();
                let mut lines = vec![format!("{} · {}", ui::t("Agent changes"), changed.len())];
                if let Some(before) = &self.checks.baseline {
                    let mixed = changed.iter().filter(|path| before.contains(path)).count();
                    lines.push(format!(
                        "{} · {}    {} · {mixed}",
                        ui::t("Pre-existing changes"),
                        before.len(),
                        ui::t("Mixed changes")
                    ));
                } else {
                    lines.push(ui::t("No baseline captured for this session.").into());
                }
                Some(lines.join("\n"))
            }
            PromptLocalCommand::Debug => {
                let (_, frame) = project.active_debug_session(cx)?;
                let path = project.project_path_for_absolute_path(&frame.path, cx)?;
                let entry = project.entry_for_path(&path, cx)?;
                if entry.is_private || entry.is_external {
                    return None;
                }
                let buffer = project.get_open_buffer(&path, cx)?.read(cx);
                if !frame.position.is_valid(buffer) {
                    return None;
                }
                let line = frame.position.to_point(buffer).row + 1;
                Some(format!(
                    "{} · {}:{line}",
                    ui::t("Paused"),
                    path.path.as_unix_str()
                ))
            }
            PromptLocalCommand::Test => {
                // IDE reports have a worktree and an import revision, but no
                // agent call ID. Keep them separate from the turn's commands.
                let mut lines = self
                    .workspace_java_run(cx)
                    .map(|run| workspace_test_summary(&run.report))
                    .into_iter()
                    .collect::<Vec<_>>();
                let panel = self
                    .workspace
                    .upgrade()
                    .and_then(|workspace| workspace.read(cx).panel::<TerminalPanel>(cx));
                let mut task_count = 0;
                for pane in panel.iter().flat_map(|panel| panel.read(cx).panes()) {
                    for item in pane.read(cx).items() {
                        let Some(terminal) = item.downcast::<TerminalView>() else {
                            continue;
                        };
                        let Some(task) = terminal.read(cx).terminal().read(cx).task() else {
                            continue;
                        };
                        let status = match task.status {
                            TaskStatus::Running => ui::t("Running"),
                            TaskStatus::Completed { success: true } => ui::t("Completed"),
                            TaskStatus::Completed { success: false } => ui::t("Failed"),
                            TaskStatus::Unknown => ui::t("Unknown"),
                        };
                        task_count += 1;
                        lines.push(format!("{} {task_count} · {status}", ui::t("Task")));
                    }
                }
                (!lines.is_empty()).then(|| lines.join("\n"))
            }
            _ => None,
        }
    }
}

impl ThreadView {
    pub(super) fn render_checks(&self, cx: &Context<Self>) -> Option<AnyElement> {
        let command = self.checks.visible?;
        let browser = command == PromptLocalCommand::Verify;
        let result = self.checks.result.as_ref().filter(|_| browser);
        let stale = result.is_some_and(|r| {
            r.image.is_some()
                && (!self.browser_available(cx)
                    || !r.image.as_ref().is_some_and(|path| path.is_file())
                    || r.generation != self.checks.generation
                    || r.revision != Revision::capture(self.thread.read(cx).project().read(cx), cx))
        });
        let summary = if browser {
            result.map(|r| {
                if stale {
                    ui::t("Files changed. Run the check again.").to_owned()
                } else {
                    r.summary.clone()
                }
            })
        } else {
            self.check_summary(command, cx)
        };
        let failure = (command == PromptLocalCommand::Test)
            .then(|| self.failed_test_target(cx))
            .flatten();
        let idle = self.checks.task.is_none();
        let targets = self.review_targets(cx);
        let action = match command {
            PromptLocalCommand::Review => Some(("agent::OpenAgentDiff", ui::t("Review Changes"))),
            PromptLocalCommand::Debug => Some(("debug_panel::ToggleFocus", ui::t("Debugger"))),
            PromptLocalCommand::Test => Some(("task::Spawn", ui::t("Run Task"))),
            _ => None,
        };
        let can_attach = summary.is_some()
            && idle
            && !stale
            && !self.message_editor.read(cx).editor().read(cx).read_only(cx);
        let hint = match command {
            PromptLocalCommand::Debug => ui::t("Pause at a breakpoint to capture a frame."),
            _ => ui::t("No task results in this workspace."),
        };
        Some(
            v_flex()
                .id("session-checks")
                .key_context("AgentChecks")
                .tab_group()
                .on_action(|_: &menu::SelectNext, window, cx| window.focus_next(cx))
                .on_action(|_: &menu::SelectPrevious, window, cx| window.focus_prev(cx))
                .on_action(
                    cx.listener(|this, _: &editor::actions::Cancel, window, cx| {
                        this.checks.visible = None;
                        this.message_editor.focus_handle(cx).focus(window, cx);
                        cx.notify();
                    }),
                )
                .mx_2()
                .px_2()
                .py_1p5()
                .gap_1p5()
                .min_h_0()
                .max_h(relative(0.45))
                .overflow_y_scroll()
                .debug_selector(|| "session-checks".into())
                .border_t_1()
                .border_color(cx.theme().colors().border_variant)
                .child(
                    h_flex()
                        .gap_1p5()
                        .child(
                            Icon::new(command.icon())
                                .size(IconSize::Small)
                                .color(Color::Muted),
                        )
                        .child(
                            div().flex_1().min_w_0().child(
                                Label::new(command.label())
                                    .weight(gpui::FontWeight::MEDIUM)
                                    .truncate(),
                            ),
                        )
                        .child(
                            IconButton::new("close-checks", IconName::Close)
                                .icon_size(IconSize::Small)
                                .tooltip(Tooltip::text(ui::t("Close")))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.checks.visible = None;
                                    this.message_editor.focus_handle(cx).focus(window, cx);
                                    cx.notify();
                                })),
                        ),
                )
                .when(!browser && summary.is_none(), |panel| {
                    panel.child(Label::new(hint).color(Color::Muted).size(LabelSize::Small))
                })
                .when(browser, |panel| {
                    panel
                        .children(
                            self.checks
                                .inputs
                                .iter()
                                .zip([
                                    ui::t("Local URL"),
                                    ui::t("Click (optional)"),
                                    ui::t("Expected text"),
                                ])
                                .map(|(editor, title)| {
                                    h_flex()
                                        .gap_2()
                                        .child(
                                            div().w(rems(6.5)).child(
                                                Label::new(title)
                                                    .size(LabelSize::Small)
                                                    .color(Color::Muted),
                                            ),
                                        )
                                        .child(
                                            div()
                                                .track_focus(
                                                    &editor.focus_handle(cx).tab_stop(true),
                                                )
                                                .on_action(|_: &menu::Confirm, window, cx| {
                                                    window.focus_next(cx)
                                                })
                                                .flex_1()
                                                .min_w_0()
                                                .px_2()
                                                .py_1()
                                                .rounded_md()
                                                .border_1()
                                                .border_color(cx.theme().colors().border)
                                                .focus(|style| {
                                                    style.border_color(
                                                        cx.theme().colors().border_focused,
                                                    )
                                                })
                                                .bg(cx.theme().colors().editor_background)
                                                .child(editor.clone()),
                                        )
                                }),
                        )
                        .when(!targets.is_empty(), |panel| {
                            panel.child(
                                h_flex()
                                    .flex_wrap()
                                    .gap_1()
                                    .child(
                                        Label::new(ui::t("Verify step"))
                                            .size(LabelSize::Small)
                                            .color(Color::Muted),
                                    )
                                    .children(targets.iter().map(|(index, _)| {
                                        let index = *index;
                                        Button::new(
                                            ("verification-target", index),
                                            (index + 1).to_string(),
                                        )
                                        .tab_index(0_isize)
                                        .label_size(LabelSize::Small)
                                        .toggle_state(
                                            targets.len() == 1
                                                || self.checks.selected_step == Some(index),
                                        )
                                        .disabled(!idle)
                                        .on_click(
                                            cx.listener(move |this, _, _, cx| {
                                                this.checks.selected_step = Some(index);
                                                this.checks.result = None;
                                                cx.notify();
                                            }),
                                        )
                                    })),
                            )
                        })
                })
                .when_some(summary.clone(), |panel, text| {
                    panel.child(Label::new(text).size(LabelSize::Small).color(
                        if browser && (stale || result.is_some_and(|r| r.image.is_none())) {
                            Color::Warning
                        } else {
                            Color::Default
                        },
                    ))
                })
                .child(
                    h_flex()
                        .gap_1()
                        .flex_wrap()
                        .when_some(failure, |row, (run, path, line)| {
                            row.child(
                                Button::new(
                                    "failed-test-source",
                                    format!("{} · {}", ui::t("Failed"), ui::t("Go to File")),
                                )
                                .tab_index(0isize)
                                .label_size(LabelSize::Small)
                                .on_click(cx.listener(
                                    move |this, _, window, cx| {
                                        if let Some((current, target, row)) =
                                            this.failed_test_target(cx)
                                            && Arc::ptr_eq(&run, &current)
                                            && target == path
                                            && line == row
                                            && let Some(path) = target.to_str()
                                        {
                                            this.open_diff_location(
                                                path,
                                                Point::new(line.saturating_sub(1), 0),
                                                false,
                                                window,
                                                cx,
                                            );
                                        }
                                    },
                                )),
                            )
                        })
                        .when_some(action, |row, (name, label)| {
                            row.child(
                                Button::new("inspect-checks", label)
                                    .tab_index(0_isize)
                                    .label_size(LabelSize::Small)
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.open_integration(name, window, cx)
                                    })),
                            )
                        })
                        .when(browser, |row| {
                            row.child(
                                Button::new(
                                    "verify-browser",
                                    if idle {
                                        ui::t("Run check")
                                    } else {
                                        ui::t("Checking…")
                                    },
                                )
                                .tab_index(0_isize)
                                .label_size(LabelSize::Small)
                                .style(ButtonStyle::Tinted(TintColor::Accent))
                                .disabled(
                                    !idle
                                        || !self.browser_available(cx)
                                        || (targets.len() > 1
                                            && !targets.iter().any(|(index, _)| {
                                                Some(*index) == self.checks.selected_step
                                            })),
                                )
                                .on_click(cx.listener(|this, _, _, cx| this.run_browser_check(cx))),
                            )
                        })
                        .when_some(result.and_then(|r| r.image.clone()), |row, path| {
                            row.child(
                                Button::new("open-evidence", ui::t("Screenshot"))
                                    .tab_index(0_isize)
                                    .label_size(LabelSize::Small)
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.open_plan_file(path.clone(), window, cx);
                                    })),
                            )
                        })
                        .child(div().flex_1())
                        .when(can_attach, |row| {
                            row.child(
                                Button::new("attach-checks", ui::t("Add to draft"))
                                    .tab_index(0_isize)
                                    .label_size(LabelSize::Small)
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        if this
                                            .message_editor
                                            .read(cx)
                                            .editor()
                                            .read(cx)
                                            .read_only(cx)
                                        {
                                            return;
                                        }
                                        if browser
                                            && this.checks.result.as_ref().is_none_or(|r| {
                                                r.generation != this.checks.generation
                                                    || !this.browser_available(cx)
                                                    || r.image
                                                        .as_ref()
                                                        .is_some_and(|image| !image.is_file())
                                                    || r.revision
                                                        != Revision::capture(
                                                            this.thread.read(cx).project().read(cx),
                                                            cx,
                                                        )
                                            })
                                        {
                                            cx.notify();
                                            return;
                                        }
                                        if let Some(summary) = summary.as_ref() {
                                            this.message_editor.update(cx, |editor, cx| {
                                                let text = if browser {
                                                    summary.clone()
                                                } else {
                                                    format!("{}\n{summary}", command.label())
                                                };
                                                editor.append_message(
                                                    vec![text.into()],
                                                    Some("\n\n"),
                                                    window,
                                                    cx,
                                                );
                                                editor.focus_handle(cx).focus(window, cx);
                                            });
                                        }
                                        this.checks.visible = None;
                                        cx.notify();
                                    })),
                            )
                        }),
                )
                .into_any_element(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn blocks_workspace_report_counts_partial_and_failed_runs_without_leaking_messages() {
        let mut report = TestReport {
            success: false,
            cases: vec![],
            error: Some("untrusted reason".into()),
        };
        assert_eq!(
            workspace_test_summary(&report),
            "IDE · Java · Failed\nNo test report"
        );
        for status in [
            TestStatus::Passed,
            TestStatus::Failed,
            TestStatus::Error,
            TestStatus::Skipped,
        ] {
            report.cases.push(project::maven::test_run::TestCase {
                status,
                class: "Order".into(),
                name: "amount".into(),
                duration_ms: 1,
                message: Some("sensitive".into()),
                line: Some(12),
            });
        }
        assert_eq!(
            workspace_test_summary(&report),
            "IDE · Java · Failed\nPassed 1 · Failed 2 · Skipped 1"
        );
    }

    #[test]
    fn browser_check_belongs_to_one_attempt_and_a_live_screenshot() {
        let revision = || Revision {
            trees: vec![],
            documents: HashMap::default(),
        };
        let shot = tempfile::NamedTempFile::new().expect("temporary evidence");
        let record = CheckResult {
            revision: revision(),
            step: Some(("batch".into(), "first".into())),
            generation: 7,
            summary: String::new(),
            image: Some(shot.path().into()),
        };
        assert!(record.belongs_to("batch", "first", 7, &revision()));
        assert!(!record.belongs_to("batch", "second", 7, &revision()));
        assert!(!record.belongs_to("retry", "first", 7, &revision()));
        assert!(!record.belongs_to("batch", "first", 8, &revision()));
        drop(shot);
        assert!(!record.belongs_to("batch", "first", 7, &revision()));
    }

    #[test]
    fn browser_check_rejects_external_and_sensitive_targets() {
        let parse = |input: &str| {
            BrowserCheck::from_fields(&input.splitn(3, '|').map(String::from).collect::<Vec<_>>())
        };
        for invalid in [
            "https://example.com:3000 | | test",
            "http://user@localhost:3000 | | test",
            "http://localhost:3000?key=x | | test",
            "http://localhost:80 | | test",
            "http://localhost:3000 | | ",
        ] {
            assert!(parse(invalid).is_none());
        }
        let check = parse("http://127.0.0.1:8080/ | #submit | Done").expect("local");
        assert_eq!(check.selector, "#submit");
        assert_eq!(check.expected, "Done");
    }
}
