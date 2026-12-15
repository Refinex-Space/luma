use super::*;
use database_core::{SqlConsole, sql_statement_ranges};
use gpui::PromptLevel;
use gpui_tokio::Tokio;
use zeroize::Zeroizing;

struct ResultSet {
    operation: Operation,
    page: Arc<Page>,
    elapsed: u128,
}

#[derive(Default)]
pub(super) struct Execution {
    console: SqlConsole,
    script: bool,
    control: bool,
    results: Vec<ResultSet>,
    current: usize,
}

impl Drop for Execution {
    fn drop(&mut self) {
        self.console.cancel();
    }
}

impl Execution {
    pub(super) fn controlling(&self) -> bool {
        self.control
    }

    pub(super) fn manual(&self) -> bool {
        self.console.manual()
    }
    pub(super) fn clear_results(&mut self) {
        self.results.clear();
        self.current = 0;
    }
}

impl Console {
    pub(super) fn run_script(&mut self, text: String, window: &mut Window, cx: &mut Context<Self>) {
        if self.running.is_some() || self.exporting.is_some() || self.edit.is_some() {
            return;
        }
        if !self.check_target(cx) {
            return;
        }
        let Ok((session, _)) = self.panel.read(cx).query_session(&self.source) else {
            self.error = Some(ui::t("Data source changed or disconnected").into());
            cx.notify();
            return;
        };
        self.export_status = None;
        self.page = None;
        self.selection = None;
        self.detail = None;
        self.elapsed = None;
        self.error = None;
        self.execution.clear_results();
        self.execution.script = true;
        let console = self.execution.console.clone();
        console.reset_cancel();
        let panel = self.panel.clone();
        let source = self.source.clone();
        let engine = source.engine;
        let parse = cx.background_spawn(async move {
            let ranges = sql_statement_ranges(engine, &text)?;
            ranges
                .into_iter()
                .map(|range| {
                    text.get(range)
                        .map(|sql| Operation::Query(sql.into()))
                        .ok_or_else(|| anyhow::anyhow!("Invalid SQL tokens"))
                })
                .collect::<anyhow::Result<Vec<_>>>()
        });
        self.running = Some(cx.spawn_in(window, async move |this, cx| {
            let result = async {
                let operations = parse.await?;
                for operation in operations {
                    anyhow::ensure!(session.active(), "Database session closed");
                    anyhow::ensure!(
                        !console.cancelled(),
                        "Script stopped before the next statement"
                    );
                    let started = Instant::now();
                    let task = cx.update(|window, cx| {
                        DatabasePanel::run_console(
                            panel.clone(),
                            source.clone(),
                            operation.clone(),
                            console.clone(),
                            window,
                            cx,
                        )
                    })?;
                    let output = task.await;
                    if output.is_ok()
                        && source
                            .risk(&operation)
                            .is_ok_and(|risk| risk == database_core::Risk::Schema)
                    {
                        cx.update(|window, cx| {
                            panel.update(cx, |panel, cx| panel.schema_changed(&source, window, cx))
                        })?;
                    }
                    let elapsed = started.elapsed().as_millis();
                    this.update(cx, |this, cx| {
                        this.record_history(&operation, output.is_ok(), elapsed, cx);
                        this.elapsed = Some(elapsed);
                        if let Ok(page) = output {
                            this.execution.current = this.execution.results.len();
                            this.execution.results.push(ResultSet {
                                operation,
                                page: Arc::new(page),
                                elapsed,
                            });
                            this.select_result(this.execution.current, cx);
                            Ok(())
                        } else {
                            output.map(|_| ())
                        }
                    })??;
                }
                anyhow::Ok(())
            }
            .await;
            this.update(cx, |this, cx| {
                this.running = None;
                this.execution.script = false;
                if let Err(error) = result {
                    this.error = Some(ui::t(&error.to_string()).to_owned().into());
                }
                cx.notify();
            })
            .log_err();
        }));
        cx.notify();
    }

    pub(super) fn stop_sql(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.execution.control {
            return true;
        }
        if !self.execution.script {
            return false;
        }
        self.execution.console.cancel();
        self.editor.focus_handle(cx).focus(window, cx);
        cx.notify();
        true
    }

    fn select_result(&mut self, index: usize, cx: &mut Context<Self>) {
        let Some(result) = self.execution.results.get(index) else {
            return;
        };
        self.export_status = None;
        self.operation = result.operation.clone();
        self.page = Some(result.page.clone());
        self.elapsed = Some(result.elapsed);
        self.execution.current = index;
        self.column_start = 0;
        self.selection = None;
        self.detail = None;
        self.prepare_columns(cx);
        cx.notify();
    }

    pub(super) fn result_tabs(&self, cx: &Context<Self>) -> impl IntoElement {
        let count = self.execution.results.len();
        h_flex().when(count > 1, |bar| {
            let mut tabs = h_flex()
                .id("query-result-tabs")
                .min_w_0()
                .flex_1()
                .gap_1()
                .overflow_x_scroll();
            for (index, result) in self.execution.results.iter().enumerate() {
                let caption = format!("{} {}", ui::t("Results"), index + 1);
                tabs = tabs.child(
                    Button::new(("result-set", index), caption)
                        .label_size(LabelSize::Small)
                        .toggle_state(index == self.execution.current)
                        .selected_style(ButtonStyle::Filled)
                        .tooltip(Tooltip::text(format!(
                            "{} · {} ms",
                            row_count_label(&result.page),
                            result.elapsed
                        )))
                        .disabled(self.running.is_some() || self.exporting.is_some())
                        .on_click(cx.listener(move |this, _, _, cx| this.select_result(index, cx))),
                );
            }
            bar.w_full()
                .px_2()
                .py_0p5()
                .flex_none()
                .gap_1()
                .child(tabs)
                .child(
                    Label::new(format!("{} / {count}", self.execution.current + 1))
                        .color(Color::Muted)
                        .size(LabelSize::Small),
                )
        })
    }

    pub(super) fn start_transaction(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.running.is_some()
            || self.exporting.is_some()
            || self.execution.manual()
            || self.edit.is_some()
        {
            return;
        }
        if !self.check_target(cx) {
            return;
        }
        let Ok((session, credential)) = self.panel.read(cx).query_session(&self.source) else {
            self.error = Some(ui::t("Data source changed or disconnected").into());
            cx.notify();
            return;
        };
        let provider = crate::credentials(cx);
        let app = cx.to_async();
        let console = self.execution.console.clone();
        let key = session.configured_source().credential_key();
        #[cfg(test)]
        let audit = cx.global::<crate::tests::Audit>().0.clone();
        #[cfg(not(test))]
        let audit = paths::database_dir().join("database-audit.log");
        self.execution.control = true;
        self.error = None;
        self.running = Some(cx.spawn_in(window, async move |this, cx| {
            let outcome = async {
                let secret = if credential {
                    let stored = provider
                        .read_credentials(&key, &app)
                        .await
                        .map_err(|_| anyhow::anyhow!("Cannot read system credentials"))?
                        .ok_or_else(|| {
                            anyhow::anyhow!("Saved credential missing. Edit the data source")
                        })?;
                    Zeroizing::new(
                        String::from_utf8(stored.1)
                            .map_err(|_| anyhow::anyhow!("Invalid credential encoding"))?,
                    )
                } else {
                    Zeroizing::new(String::new())
                };
                Tokio::spawn_result(
                    cx,
                    async move { console.begin(session, secret, audit).await },
                )
                .await
            }
            .await;
            this.update(cx, |this, cx| this.finish_control(outcome, cx))
                .log_err();
        }));
        cx.notify();
    }

    pub(super) fn end_transaction(
        &mut self,
        commit: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.running.is_some() || !self.execution.manual() {
            return;
        }
        let confirmation = commit.then(|| {
            window.prompt(
                PromptLevel::Critical,
                ui::t("Commit transaction?"),
                Some(&format!(
                    "{}\n{}",
                    crate::connection_target(&self.source),
                    ui::t("All pending changes will be committed.")
                )),
                &[ui::t("Cancel"), ui::t("Commit")],
                cx,
            )
        });
        let console = self.execution.console.clone();
        self.execution.control = true;
        self.running = Some(cx.spawn_in(window, async move |this, cx| {
            if let Some(confirmation) = confirmation
                && confirmation.await != Ok(1)
            {
                this.update(cx, |this, cx| {
                    this.running = None;
                    this.execution.control = false;
                    cx.notify();
                })
                .log_err();
                return;
            }
            let outcome =
                Tokio::spawn_result(cx, async move { console.finish(commit).await }).await;
            this.update(cx, |this, cx| this.finish_control(outcome, cx))
                .log_err();
        }));
        cx.notify();
    }

    fn finish_control(&mut self, outcome: anyhow::Result<()>, cx: &mut Context<Self>) {
        self.running = None;
        self.execution.control = false;
        self.error = outcome
            .err()
            .map(|error| ui::t(&error.to_string()).to_owned().into());
        self.export_status = None;
        self.page = None;
        self.selection = None;
        self.detail = None;
        self.elapsed = None;
        self.execution.clear_results();
        cx.notify();
    }

    pub(super) fn transaction_tools(&self, cx: &Context<Self>) -> impl IntoElement {
        let busy = self.running.is_some()
            || self.exporting.is_some()
            || self.edit.is_some()
            || self.source.lists_databases();
        let manual = self.execution.manual();
        let interrupted = self.execution.console.interrupted();
        h_flex()
            .gap_1()
            .when(!manual, |bar| {
                bar.child(
                    Button::new("start-transaction", ui::t("Begin"))
                        .disabled(busy || !self.target_active(cx))
                        .tooltip(Tooltip::text(ui::t("Start a manual transaction")))
                        .on_click(
                            cx.listener(|this, _, window, cx| this.start_transaction(window, cx)),
                        ),
                )
            })
            .when(manual, |bar| {
                bar.child(
                    Label::new(if interrupted {
                        ui::t("Interrupted")
                    } else {
                        ui::t("Transaction")
                    })
                    .size(LabelSize::Small)
                    .color(Color::Warning),
                )
                .child(
                    Button::new("commit-transaction", ui::t("Commit"))
                        .disabled(busy || interrupted)
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.end_transaction(true, window, cx)
                        })),
                )
                .child(
                    Button::new("rollback-transaction", ui::t("Roll back"))
                        .disabled(busy)
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.end_transaction(false, window, cx)
                        })),
                )
            })
            .when(
                self.execution.script && self.execution.console.cancelled(),
                |bar| bar.child(Label::new(ui::t("Cancelling…")).size(LabelSize::Small)),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use database_core::{Grant, Session};
    use gpui::{TestAppContext, VisualTestContext};
    use std::time::Duration;
    use uuid::Uuid;

    fn wait(console: &Entity<Console>, cx: &mut VisualTestContext, question: Option<(&str, &str)>) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            cx.run_until_parked();
            if cx.has_pending_prompt() {
                let (expected, answer) = question.expect("Unexpected database approval request");
                assert!(
                    cx.pending_prompt()
                        .is_some_and(|(_, detail)| detail.contains(expected))
                );
                cx.simulate_prompt_answer(answer);
                return;
            }
            if console.read_with(cx, |view, _| view.running.is_none()) {
                assert!(question.is_none(), "Missing approval request");
                return;
            }
            std::thread::yield_now();
        }
        assert!(Instant::now() < deadline, "Database console did not finish");
    }

    #[gpui::test]
    async fn sqlite_script_results_and_transaction_approval(cx: &mut TestAppContext) {
        let directory = tempfile::tempdir().expect("Temporary database fixture");
        let db_path = directory.path().join("grid.sqlite");
        std::fs::File::create_new(&db_path).expect("Create isolated SQLite file");
        let source = Source {
            id: Uuid::new_v4(),
            name: "Script fixture".into(),
            engine: Engine::Sqlite,
            route: Default::default(),
            host: String::new(),
            port: 0,
            user: String::new(),
            database: db_path.to_string_lossy().into_owned(),
            tls: false.into(),
            ca_cert: String::new(),
            read_only: false,
            production: false,
        };
        cx.executor().allow_parking();
        cx.update(|cx| {
            let store = settings::SettingsStore::test(cx);
            cx.set_global(store);
            cx.set_global(db::AppDatabase::test_new());
            cx.set_global(crate::tests::Audit(directory.path().join("audit.log")));
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            editor::init(cx);
            gpui_tokio::init(cx);
        });
        let project = project::Project::test(fs::FakeFs::new(cx.executor()), [], cx).await;
        let (multi, cx) = cx
            .add_window_view(|window, cx| workspace::MultiWorkspace::test_new(project, window, cx));
        let workspace = multi.read_with(cx, |multi, _| multi.workspace().clone());
        workspace.update_in(cx, crate::add_to_workspace);
        cx.run_until_parked();
        let panel = workspace
            .read_with(cx, |workspace, cx| workspace.panel::<DatabasePanel>(cx))
            .expect("Database panel");
        panel.update_in(cx, |panel, window, cx| {
            panel.sources.push(crate::Saved {
                source: source.clone(),
                credential: false,
                group: String::new(),
            });
            panel.connections.insert(
                source.id,
                crate::Connection {
                    columns: Default::default(),
                    revision: Uuid::new_v4(),
                    session: Session::new(source.clone(), Grant::None),
                    page: Page::default(),
                    filter: String::new(),
                },
            );
            super::super::open(
                cx.entity(),
                source,
                Operation::Query("SELECT 1".into()),
                None,
                window,
                cx,
            );
        });
        cx.run_until_parked();
        let console = workspace
            .read_with(cx, |workspace, cx| workspace.active_item_as::<Console>(cx))
            .expect("SQL workbench");
        let run = |input: &str, cx: &mut VisualTestContext| {
            console.update_in(cx, |view, window, cx| {
                view.run_script(input.into(), window, cx)
            })
        };
        run(
            "SELECT 11; SELECT 22; SELECT * FROM missing_table; SELECT 33",
            cx,
        );
        wait(&console, cx, None);
        console.update(cx, |view, cx| {
            assert!(view.error.is_some());
            assert_eq!(view.execution.results.len(), 2);
            view.select_result(0, cx);
            assert_eq!(
                view.page.as_ref().map(|page| &page.rows),
                Some(&vec![vec![Some("11".into())]])
            );
        });
        run("CREATE TABLE demo(id INTEGER PRIMARY KEY)", cx);
        wait(&console, cx, Some(("CREATE TABLE", "Apply once")));
        wait(&console, cx, None);
        console.update_in(cx, |view, window, cx| view.start_transaction(window, cx));
        wait(&console, cx, None);
        assert!(console.read_with(cx, |view, _| view.execution.manual()));
        run(
            "INSERT INTO demo VALUES (1); INSERT INTO demo VALUES (2); SELECT * FROM demo",
            cx,
        );
        wait(&console, cx, Some(("VALUES (1)", "Apply once")));
        wait(&console, cx, Some(("VALUES (2)", "Cancel")));
        wait(&console, cx, None);
        assert_eq!(
            console.read_with(cx, |view, _| view.execution.results.len()),
            1
        );
        console.update_in(cx, |view, window, cx| {
            view.end_transaction(true, window, cx)
        });
        wait(&console, cx, Some(("All pending changes", "Cancel")));
        wait(&console, cx, None);
        assert!(console.read_with(cx, |view, _| view.execution.manual()
            && view.execution.results.len() == 1));
        console.update_in(cx, |view, window, cx| {
            view.end_transaction(false, window, cx)
        });
        wait(&console, cx, None);
        run("SELECT count(*) FROM demo", cx);
        wait(&console, cx, None);
        console.read_with(cx, |view, _| {
            assert!(!view.execution.manual());
            assert_eq!(
                view.page.as_ref().map(|page| &page.rows),
                Some(&vec![vec![Some("0".into())]])
            );
        });
    }
}
