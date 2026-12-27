use super::*;
use database_core::{SqlConsole, sql_statement_ranges};
use gpui::PromptLevel;
use gpui_tokio::Tokio;
use zeroize::Zeroizing;

struct ResultSet {
    operation: Operation,
    page: Arc<Page>,
    elapsed: u128,
    offset: u64,
    previous: Vec<u64>,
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
    pub(super) fn controller(&self) -> SqlConsole {
        self.console.clone()
    }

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
        self.finder = None;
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
                                offset: 0,
                                previous: Vec::new(),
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

    pub(super) fn select_result(&mut self, index: usize, cx: &mut Context<Self>) {
        let Some(result) = self.execution.results.get(index) else {
            return;
        };
        self.export_status = None;
        self.operation = result.operation.clone();
        self.finder = None;
        self.page = Some(result.page.clone());
        self.elapsed = Some(result.elapsed);
        self.execution.current = index;
        self.column_start = 0;
        self.selection = None;
        self.detail = None;
        self.prepare_columns(cx);
        cx.notify();
    }

    pub(super) fn query_offset(&self) -> u64 {
        self.execution
            .results
            .get(self.execution.current)
            .map_or(0, |result| result.offset)
    }

    pub(super) fn has_previous_query_page(&self) -> bool {
        self.execution
            .results
            .get(self.execution.current)
            .is_some_and(|result| !result.previous.is_empty())
    }

    pub(super) fn has_query_pages(&self) -> bool {
        self.source.engine.is_sql()
            && matches!(self.operation, Operation::Query(_))
            && self
                .execution
                .results
                .get(self.execution.current)
                .is_some_and(|result| result.page.next.is_some() || result.offset > 0)
    }

    pub(super) fn turn_query_page(
        &mut self,
        next: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.has_query_pages()
            || self.execution.manual()
            || self.running.is_some()
            || self.exporting.is_some()
            || !self.check_target(cx)
        {
            return;
        }
        let index = self.execution.current;
        let Some(result) = self.execution.results.get(index) else {
            return;
        };
        let Operation::Query(sql) = &result.operation else {
            return;
        };
        let offset = if next {
            result
                .page
                .next
                .and_then(|count| result.offset.checked_add(count))
        } else {
            result.previous.last().copied()
        };
        let Some(offset) = offset else { return };
        let Some(operation) = self.source.query_page(sql, offset) else {
            self.error =
                Some(ui::t("Cannot page this query. Use an explicit LIMIT and OFFSET.").into());
            cx.notify();
            return;
        };
        let original = result.page.clone();
        let controller = self.execution.console.clone();
        controller.reset_cancel();
        self.execution.script = true;
        self.error = None;
        self.export_status = None;
        let started = Instant::now();
        let read = DatabasePanel::run_console(
            self.panel.clone(),
            self.source.clone(),
            operation,
            controller,
            window,
            cx,
        );
        self.running = Some(cx.spawn(async move |view, cx| {
            let outcome = read.await;
            view.update(cx, |view, cx| {
                view.running = None;
                view.execution.script = false;
                if !view.target_active(cx) || view.execution.current != index {
                    view.error = Some(ui::t("Data source changed or disconnected").into());
                    cx.notify();
                    return;
                }
                if view.execution.console.cancelled() {
                    view.error =
                        Some(ui::t("Page change cancelled. Showing the previous result.").into());
                    cx.notify();
                    return;
                }
                let Some(result) = view
                    .execution
                    .results
                    .get_mut(index)
                    .filter(|result| Arc::ptr_eq(&result.page, &original))
                else {
                    cx.notify();
                    return;
                };
                match outcome {
                    Ok(page) if page.columns == original.columns => {
                        if next {
                            result.previous.push(result.offset);
                        } else {
                            result.previous.pop();
                        }
                        result.offset = offset;
                        result.page = Arc::new(page);
                        result.elapsed = started.elapsed().as_millis();
                        view.select_result(index, cx);
                    }
                    Ok(_) => {
                        view.error =
                            Some(ui::t("Result columns changed. Run the query again.").into())
                    }
                    Err(error) => view.error = Some(ui::t(&error.to_string()).to_owned().into()),
                }
                cx.notify();
            })
            .log_err();
        }));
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
        self.finder = None;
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
pub(super) mod tests {
    use super::*;
    use database_core::{Grant, Session};
    use gpui::{TestAppContext, VisualTestContext};
    use std::time::Duration;
    use uuid::Uuid;

    pub(in crate::console) fn wait(
        console: &Entity<Console>,
        cx: &mut VisualTestContext,
        question: Option<(&str, &str)>,
    ) {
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

    pub(in crate::console) async fn sqlite_console<'a>(
        cx: &'a mut TestAppContext,
        directory: &tempfile::TempDir,
        grant: Grant,
    ) -> (Entity<Console>, &'a mut VisualTestContext) {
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
        let files = fs::FakeFs::new(cx.executor());
        if grant == Grant::None {
            cx.update(|cx| {
                let store = settings::SettingsStore::test(cx);
                cx.set_global(store);
                cx.set_global(db::AppDatabase::test_new());
                theme_settings::init(theme::LoadThemes::JustBase, cx);
                editor::init(cx);
            });
        } else {
            agent_ui::test_support::init_test(cx);
            cx.update(|cx| {
                <dyn fs::Fs>::set_global(files.clone(), cx);
                agent_ui::test_support::init_resource_draft(cx);
            });
        }
        cx.update(|cx| {
            cx.set_global(crate::tests::Audit(directory.path().join("audit.log")));
            gpui_tokio::init(cx);
        });
        let project = if grant == Grant::None {
            project::Project::test(files, [], cx).await
        } else {
            use project::trusted_worktrees::{self, PathTrust, TrustedWorktrees};
            let root = std::path::Path::new(util::path!("/sample"));
            files
                .insert_tree(root, serde_json::json!({"notes.txt":"sample"}))
                .await;
            cx.update(|cx| trusted_worktrees::init(Default::default(), cx));
            let project = project::Project::test_with_worktree_trust(files, [root], cx).await;
            cx.update(|cx| {
                let project = project.read(cx);
                let id = project
                    .visible_worktrees(cx)
                    .next()
                    .expect("worktree")
                    .read(cx)
                    .id();
                let store = project.worktree_store();
                TrustedWorktrees::try_get_global(cx)
                    .expect("trust")
                    .update(cx, |trust, cx| {
                        trust.trust(&store, [PathTrust::Worktree(id)].into_iter().collect(), cx)
                    });
            });
            project
        };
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
        if grant != Grant::None {
            use agent_ui::{AgentPanel, test_support};
            test_support::register_test_sidebar(false, cx);
            let agent = workspace.update_in(cx, |workspace, window, cx| {
                let agent = cx.new(|cx| AgentPanel::test_new(workspace, window, cx));
                workspace.add_panel(agent.clone(), window, cx);
                agent
            });
            agent.update_in(cx, |agent, window, cx| {
                agent.open_external_thread_with_server(
                    std::rc::Rc::new(test_support::StubAgentServer::default_response()),
                    window,
                    cx,
                );
            });
            cx.run_until_parked();
            let target = cx
                .read(|cx| agent_ui::resource_target(&workspace, cx))
                .expect("test conversation");
            let source = console.read_with(cx, |view, _| view.source.clone());
            let choice = if grant == Grant::Data {
                "Include data"
            } else {
                "Metadata only"
            };
            panel.update_in(cx, |state, window, cx| {
                state.grant(source.clone(), window, cx)
            });
            cx.simulate_prompt_answer(choice);
            cx.run_until_parked();
            assert!(panel.read_with(cx, |state, _| {
                state
                    .share_for(&source, target.thread_id())
                    .is_some_and(|share| share.session.grant() == grant)
            }));
        }
        (console, cx)
    }

    #[gpui::test]
    async fn sqlite_script_results_and_transaction_approval(cx: &mut TestAppContext) {
        let directory = tempfile::tempdir().expect("Temporary database fixture");
        let (console, cx) = sqlite_console(cx, &directory, Grant::None).await;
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

    #[gpui::test]
    async fn changing_resource_access_preserves_a_live_ide_transaction(cx: &mut TestAppContext) {
        let directory = tempfile::tempdir().expect("temporary database");
        let (console, cx) = sqlite_console(cx, &directory, Grant::Data).await;
        let (panel, source) =
            console.read_with(cx, |view, _| (view.panel.clone(), view.source.clone()));
        let session = panel.read_with(cx, |state, _| {
            state.session(&source).expect("IDE session").0
        });
        console.update_in(cx, |view, window, cx| {
            view.run_script("CREATE TABLE pending(id INTEGER)".into(), window, cx)
        });
        wait(&console, cx, Some(("CREATE TABLE pending", "Apply once")));
        wait(&console, cx, None);
        console.update_in(cx, |view, window, cx| view.start_transaction(window, cx));
        wait(&console, cx, None);
        console.update_in(cx, |view, window, cx| {
            view.run_script("INSERT INTO pending VALUES (73)".into(), window, cx)
        });
        wait(&console, cx, Some(("VALUES (73)", "Apply once")));
        wait(&console, cx, None);
        for choice in ["Metadata only", "Revoke"] {
            panel.update_in(cx, |state, window, cx| {
                state.grant(source.clone(), window, cx)
            });
            cx.simulate_prompt_answer(choice);
            cx.run_until_parked();
            assert!(session.active());
            assert_eq!(session.grant(), Grant::None);
            assert!(console.read_with(cx, |view, _| view.execution.manual()));
        }
        console.update_in(cx, |view, window, cx| {
            view.run_script("SELECT id FROM pending".into(), window, cx)
        });
        wait(&console, cx, None);
        console.read_with(cx, |view, _| {
            assert!(view.error.is_none());
            assert_eq!(
                view.page.as_ref().map(|page| &page.rows),
                Some(&vec![vec![Some("73".into())]])
            );
        });
        console.update_in(cx, |view, window, cx| {
            view.end_transaction(false, window, cx)
        });
        wait(&console, cx, None);
        assert!(!console.read_with(cx, |view, _| view.execution.manual()));
    }

    #[gpui::test]
    async fn grid_keeps_raw_copy_values_and_column_identity(cx: &mut TestAppContext) {
        let directory = tempfile::tempdir().expect("Temporary database fixture");
        let (console, cx) = sqlite_console(cx, &directory, Grant::None).await;
        let mut page = Page {
            columns: vec!["id".into(), "code".into(), "note".into()],
            rows: vec![
                vec![
                    Some("-7".into()),
                    Some("0012".into()),
                    Some("a\nb\tc".into()),
                ],
                vec![None, Some("0013".into()), Some(String::new())],
            ],
            numeric_cells: vec![vec![true, false, false], vec![false; 3]],
            ..Default::default()
        };
        assert!(numeric_column(&page, 0));
        assert!(!numeric_column(&page, 1));
        let layout = |page, cx: &mut VisualTestContext| {
            console.update(cx, |view, cx| {
                view.load(page, cx);
                view.grid_columns
                    .as_ref()
                    .expect("columns")
                    .widths
                    .entity_id()
            })
        };
        let initial = layout(page.clone(), cx);
        for (selection, expected) in [
            (Selection::Cell(0, 2), "a\nb\tc"),
            (Selection::Cell(1, 0), "NULL"),
            (Selection::Cell(1, 2), ""),
            (Selection::Column(1), "0012\n0013"),
            (Selection::Row(0), "-7\t0012\ta b c"),
        ] {
            console.update_in(cx, |view, window, cx| {
                view.select(selection, false, window, cx)
            });
            cx.run_until_parked();
            cx.dispatch_action(editor::actions::Copy);
            assert_eq!(
                cx.read_from_clipboard(),
                Some(ClipboardItem::new_string(expected.into()))
            );
        }
        assert_eq!(initial, layout(page.clone(), cx));
        page.columns.reverse();
        assert_ne!(initial, layout(page, cx));
    }

    #[gpui::test]
    async fn selection_menu_previews_only_selected_text_and_enforces_the_limit(
        cx: &mut TestAppContext,
    ) {
        let directory = tempfile::tempdir().expect("Temporary database fixture");
        let (console, cx) = sqlite_console(cx, &directory, Grant::Data).await;
        let editor = console.read_with(cx, |view, _| view.editor.clone());
        let open_menu = |selection: &str, cx: &mut VisualTestContext| {
            let prefix = "SELECT 'private';\n";
            cx.focus(&editor);
            editor.update_in(cx, |editor, window, cx| {
                editor.set_text(format!("{prefix}{selection}\nSELECT 'hidden';"), window, cx);
                let start = MultiBufferOffset(prefix.len());
                let end = MultiBufferOffset(prefix.len() + selection.len());
                editor.change_selections(Default::default(), window, cx, |selections| {
                    selections.select_ranges([start..end])
                });
            });
            cx.run_until_parked();
            cx.dispatch_action(editor::actions::OpenContextMenu);
            cx.run_until_parked();
        };
        open_menu("", cx);
        assert!(!editor.read_with(cx, |editor, _| editor.has_mouse_context_menu()));
        assert!(!cx.has_pending_prompt());
        let add = |cx: &mut VisualTestContext| {
            assert!(editor.read_with(cx, |editor, _| editor.has_mouse_context_menu()));
            for _ in 0..3 {
                cx.update(|window, cx| {
                    window.draw(cx).clear(cx);
                    window.simulate_next_frame(cx);
                });
                cx.run_until_parked();
            }
            cx.dispatch_action(menu::SelectFirst);
            cx.dispatch_action(menu::Confirm);
            cx.run_until_parked();
        };
        let selection = "SELECT '李尧';";
        open_menu(selection, cx);
        add(cx);
        let (prompt, preview) = cx.pending_prompt().expect("approval preview");
        assert_eq!(prompt, ui::t("Preview context for your model provider"));
        assert!(preview.contains(selection));
        assert!(!preview.contains("private") && !preview.contains("hidden"));
        cx.simulate_prompt_answer(ui::t("Cancel"));
        cx.run_until_parked();
        assert!(!cx.has_pending_prompt());
        open_menu(&"字".repeat(2049), cx);
        add(cx);
        let (prompt, _) = cx.pending_prompt().expect("selection too large");
        assert_eq!(
            prompt,
            ui::t("Select up to 2048 characters to add to Agent")
        );
        cx.simulate_prompt_answer(ui::t("OK"));
    }

    #[gpui::test]
    async fn database_draft_requires_unchanged_recipient_and_explicit_sample_review(
        cx: &mut TestAppContext,
    ) {
        use crate::tests::wait_for_prompt;
        let directory = tempfile::tempdir().expect("temporary database");
        let (console, cx) = sqlite_console(cx, &directory, Grant::Data).await;
        let (panel, source) =
            console.read_with(cx, |view, _| (view.panel.clone(), view.source.clone()));
        let draft = panel.read_with(cx, |state, cx| {
            let workspace = state.workspace.upgrade().expect("workspace");
            let agent = workspace
                .read(cx)
                .panel::<agent_ui::AgentPanel>(cx)
                .expect("agent");
            let thread = agent.read(cx).active_thread_view(cx).expect("conversation");
            thread.read(cx).message_editor.clone()
        });
        let id = Uuid::new_v4();
        let attach = |cx: &mut VisualTestContext| {
            console.update_in(cx, |view, window, cx| {
                let mut grid = Page::new(&["title", "password_hash"]);
                grid.result_id = Some(id);
                grid.push(vec![Some("reviewed".into()), Some("omit-me".into())]);
                view.load(grid, cx);
                view.attach_results(window, cx);
            });
            assert!(
                cx.pending_prompt()
                    .is_some_and(|(_, detail)| detail.contains("reviewed")
                        && !detail.contains("omit-me")
                        && !detail.contains(&id.to_string()))
            );
        };
        attach(cx);
        draft.update_in(cx, |editor, window, cx| {
            editor.set_text("Keep this draft", window, cx)
        });
        cx.simulate_prompt_answer("Add to draft");
        cx.run_until_parked();
        assert_eq!(
            draft.read_with(cx, |draft, cx| draft.text(cx)),
            "Keep this draft"
        );
        cx.simulate_prompt_answer("OK");
        attach(cx);
        cx.simulate_prompt_answer("Add to draft");
        cx.run_until_parked();
        let text = draft.read_with(cx, |draft, cx| draft.text(cx));
        assert!(text.contains("reviewed") && text.contains("[redacted]"));
        assert!(
            !text.contains("omit-me")
                && !text.contains(&id.to_string())
                && !text.contains(&source.id.to_string())
                && !text.contains(&source.database)
        );
        attach(cx);
        panel.update(cx, |panel, _| panel.revoke_source(source.id));
        cx.simulate_prompt_answer("Add to draft");
        cx.run_until_parked();
        assert_eq!(draft.read_with(cx, |draft, cx| draft.text(cx)), text);
        cx.simulate_prompt_answer("OK");

        let create = "CREATE TABLE books (id INTEGER PRIMARY KEY, title TEXT DEFAULT 'local_only')";
        let task = cx.update(|window, cx| {
            DatabasePanel::run(
                panel.clone(),
                source.clone(),
                Operation::Query(create.into()),
                window,
                cx,
            )
        });
        wait_for_prompt(cx, create);
        cx.simulate_prompt_answer("Apply once");
        task.await.expect("local schema");
        cx.update(|window, cx| {
            crate::external::preview(panel.clone(), source, "books".into(), window, cx)
        });
        wait_for_prompt(cx, "untrusted_schema");
        assert!(
            cx.pending_prompt()
                .is_some_and(|(_, detail)| !detail.contains("local_only"))
        );
        cx.simulate_prompt_answer("Add schema to draft");
        cx.run_until_parked();
        let final_text = draft.read_with(cx, |draft, cx| draft.text(cx));
        assert!(final_text.starts_with(&text) && final_text.contains("untrusted_schema"));
        assert!(!final_text.contains("local_only"));
        assert!(panel.read_with(cx, |state, _| state.shares.is_empty()));
    }

    #[gpui::test]
    async fn legacy_database_policy_can_revoke_an_approval_in_progress(cx: &mut TestAppContext) {
        use agent_ui::resources::Group;
        use std::{cell::Cell, rc::Rc};

        let directory = tempfile::tempdir().expect("temporary database");
        let (console, cx) = sqlite_console(cx, &directory, Grant::None).await;
        let (panel, source) =
            console.read_with(cx, |view, _| (view.panel.clone(), view.source.clone()));
        let blocked = Rc::new(Cell::new(false));
        let target = crate::tests::test_target(&panel, cx).with_test_policy({
            let blocked = blocked.clone();
            let rule = format!("RequestChange {}", source.id);
            move |_, inputs, _| !(blocked.get() && inputs.contains(&rule))
        });
        panel.update_in(cx, |panel, window, cx| {
            panel.review_access(source.clone(), target.clone(), window, cx)
        });
        cx.simulate_prompt_answer("Include data");
        cx.run_until_parked();
        let reference = panel.read_with(cx, |panel, _| {
            panel
                .share_for(&source, target.thread_id())
                .expect("shared database")
                .reference()
        });
        let statement = "CREATE TABLE forbidden(id INTEGER)";
        let pending = cx.cx.update(|cx| {
            target.dispatch_test(
                Group::Database,
                reference,
                "request_change",
                serde_json::json!({"text":statement}),
                cx,
            )
        });
        crate::tests::wait_for_prompt(cx, statement);
        blocked.set(true);
        cx.simulate_prompt_answer("Apply once");
        assert_eq!(
            pending.await.expect_err("policy changed").to_string(),
            "restricted"
        );
        let catalog = cx
            .cx
            .update(|cx| {
                target.dispatch_test(
                    Group::Database,
                    reference,
                    "catalog",
                    serde_json::json!({}),
                    cx,
                )
            })
            .await
            .expect("still allowed to read metadata");
        assert!(!catalog.to_string().contains("forbidden"));
    }

    #[gpui::test]
    async fn serialized_selection_cannot_hide_sensitive_json(cx: &mut TestAppContext) {
        let directory = tempfile::tempdir().expect("temporary database");
        let (console, cx) = sqlite_console(cx, &directory, Grant::Data).await;
        let (panel, source) =
            console.read_with(cx, |view, _| (view.panel.clone(), view.source.clone()));
        let selected = r#"SELECT '{"password":"synthetic-marker"}'"#;
        let mut grid = Page::new(&["label"]);
        grid.push(vec![Some(selected.into())]);
        for page in [None, Some(&grid)] {
            cx.update(|window, cx| {
                DatabasePanel::attach(
                    panel.clone(),
                    &source,
                    &Operation::Query(selected.into()),
                    page,
                    window,
                    cx,
                );
            });
            assert!(cx.pending_prompt().is_some_and(|(label, detail)| {
                label == ui::t("Remove sensitive values before sharing database context.")
                    && !detail.contains("synthetic-marker")
            }));
            cx.simulate_prompt_answer("OK");
            cx.run_until_parked();
        }
    }

    #[gpui::test]
    async fn metadata_access_does_not_expose_selection_text(cx: &mut TestAppContext) {
        let directory = tempfile::tempdir().expect("Temporary database fixture");
        let (console, cx) = sqlite_console(cx, &directory, Grant::Metadata).await;
        console.update_in(cx, |view, window, cx| {
            let (range, revision) = view.editor.update(cx, |editor, cx| {
                let display = editor.display_snapshot(cx);
                let buffer = display.buffer_snapshot();
                let range = MultiBufferOffset(0)..buffer.len();
                editor.change_selections(Default::default(), window, cx, |selections| {
                    selections.select_ranges([range.clone()])
                });
                (range, buffer.edit_count())
            });
            view.attach_selection(range, revision, window, cx);
        });
        let (prompt, detail) = cx.pending_prompt().expect("permission required");
        assert_eq!(prompt, ui::t("Share access in the Database panel first"));
        assert!(!detail.contains("SELECT 1"));
        cx.simulate_prompt_answer(ui::t("OK"));
    }
}
