mod results;

use super::*;
use database_core::{Risk, SqlConsole};
use gpui::PromptLevel;
use gpui_tokio::Tokio;
use results::{Message, Origin, ResultSet, Statement, session_label};
use std::time::Duration;

#[derive(Default)]
pub(super) struct Execution {
    console: SqlConsole,
    script: bool,
    control: bool,
    results: Vec<ResultSet>,
    current: Option<usize>,
    messages: Vec<Message>,
    control_message: Option<String>,
    batch: u64,
    generation: u64,
    last_id: usize,
    tab_scroll: gpui::ScrollHandle,
    started: Option<Instant>,
    ticker: Option<Task<()>>,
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

    fn track(&mut self, cx: &mut Context<Console>) {
        self.ticker = if self.started.is_some() || self.manual() {
            Some(cx.spawn(async move |view, cx| {
                let mut interrupted = false;
                loop {
                    let Ok(running) =
                        view.read_with(cx, |view, _| view.execution.started.is_some())
                    else {
                        return;
                    };
                    let delay = if running { 250 } else { 1000 };
                    cx.background_executor()
                        .timer(Duration::from_millis(delay))
                        .await;
                    let Ok(keep) = view.update(cx, |view, cx| {
                        let execution = &view.execution;
                        let expired = execution.console.rolled_back_on_expiry();
                        if execution.started.is_some()
                            || interrupted != execution.console.interrupted()
                            || expired
                        {
                            interrupted = execution.console.interrupted();
                            cx.notify();
                        }
                        execution.started.is_some() || execution.manual() && !expired
                    }) else {
                        return;
                    };
                    if !keep {
                        return;
                    }
                }
            }))
        } else {
            None
        };
    }

    fn begin_query(&mut self, cx: &mut Context<Console>) {
        self.script = true;
        self.console.reset_cancel();
        self.started = Some(Instant::now());
        self.track(cx);
    }

    fn end_query(&mut self, cx: &mut Context<Console>) {
        self.script = false;
        self.started = None;
        self.track(cx);
    }
}

impl Console {
    fn statement_input(&self, text: &str, cx: &mut Context<Self>) -> Option<(usize, usize, usize)> {
        self.editor.update(cx, |editor, cx| {
            let display = editor.display_snapshot(cx);
            let selection = editor.selections.newest::<MultiBufferOffset>(&display);
            let buffer = display.buffer_snapshot();
            if buffer.len().0 > MAX_CELL {
                return None;
            }
            let full = buffer.text();
            let offset = if full == text {
                0
            } else if !selection.is_empty()
                && full.get(selection.start.0..selection.end.0) == Some(text)
            {
                selection.start.0
            } else {
                let range =
                    sql::statement_range(self.source.engine, &full, selection.head().0).ok()?;
                if full.get(range.clone())? != text {
                    return None;
                }
                range.start
            };
            let prefix = full.get(..offset)?;
            Some((
                offset,
                prefix.matches('\n').count() + 1,
                prefix.rsplit('\n').next()?.chars().count() + 1,
            ))
        })
    }

    pub(super) fn run_script(&mut self, text: String, window: &mut Window, cx: &mut Context<Self>) {
        if self.running.is_some() || self.exporting.is_some() || self.has_drafts() || self.snapshot
        {
            return;
        }
        if sql::composing(&self.editor, window, cx) || !self.check_target(cx) {
            return;
        }
        let Ok((session, _)) = self.panel.read(cx).query_session(&self.source) else {
            self.error = Some(ui::t("Data source changed or disconnected").into());
            cx.notify();
            return;
        };
        if self.execution.console.interrupted() {
            self.error = Some(
                ui::t("Transaction unavailable. End this session before running another query")
                    .into(),
            );
            cx.notify();
            return;
        }
        let base = self.statement_input(&text, cx);
        self.export_status = None;
        self.error = None;
        self.execution.begin_query(cx);
        let console = self.execution.controller();
        let panel = self.panel.clone();
        let source = self.source.clone();
        let origin = Arc::new(Origin {
            source: source.clone(),
            session: session.id,
            generation: self.execution.generation,
            manual: self.execution.manual(),
        });
        let parse = cx.background_spawn(async move { Statement::parse(origin, text, base) });
        self.running = Some(cx.spawn_in(window, async move |this, cx| {
            let result = async {
                let statements = parse.await?;
                this.update(cx, |view, _| view.execution.reserve(statements.len()))??;
                for statement in statements {
                    anyhow::ensure!(
                        !console.cancelled(),
                        "Script stopped before the next statement"
                    );
                    let operation = statement.operation();
                    let started = Instant::now();
                    let task = cx.update(|window, cx| {
                        anyhow::ensure!(
                            session.active()
                                && panel
                                    .read(cx)
                                    .query_session(&source)
                                    .is_ok_and(|(current, _)| current.id == session.id),
                            "Data source changed or disconnected"
                        );
                        anyhow::Ok(DatabasePanel::run_console(
                            panel.clone(),
                            source.clone(),
                            operation.clone(),
                            console.clone(),
                            window,
                            cx,
                        ))
                    })??;
                    let output = task.await;
                    let elapsed = started.elapsed().as_millis();
                    this.update_in(cx, |view, window, cx| {
                        anyhow::ensure!(
                            session.active()
                                && view.target_active(cx)
                                && view.binding.as_deref() == Some(&session.id)
                                && view.source == source,
                            "Data source changed or disconnected"
                        );
                        if output.is_ok() && statement.risk == Some(Risk::Schema) {
                            panel.update(cx, |panel, cx| panel.schema_changed(&source, window, cx));
                        }
                        view.record_history(&operation, output.is_ok(), elapsed, cx);
                        view.execution.record(statement.clone(), elapsed, &output);
                        let page = output?;
                        if !console.cancelled() || statement.risk.is_some_and(Risk::changes) {
                            view.accept_result(statement, page, elapsed, cx);
                        }
                        anyhow::Ok(())
                    })??;
                }
                anyhow::Ok(())
            }
            .await;
            this.update(cx, |view, cx| {
                view.running = None;
                view.execution.end_query(cx);
                if let Err(error) = result {
                    view.error = Some(ui::t(&error.to_string()).to_owned().into());
                } else if view.execution.console.cancelled() {
                    view.execution.control_message =
                        Some(ui::t("Query completed before cancellation").to_owned());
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

    pub(super) fn replace_loaded_result(
        &mut self,
        expected: &Arc<Page>,
        replacement: Arc<Page>,
    ) -> bool {
        let Some(result) = self
            .execution
            .current
            .and_then(|index| self.execution.results.get_mut(index))
            .filter(|result| Arc::ptr_eq(expected, &result.page))
        else {
            return false;
        };
        result.page = replacement.clone();
        self.page = Some(replacement);
        true
    }

    pub(super) fn query_offset(&self) -> u64 {
        self.execution.active().map_or(0, |result| result.offset)
    }

    pub(super) fn has_previous_query_page(&self) -> bool {
        self.execution
            .active()
            .is_some_and(|result| !result.previous.is_empty())
    }

    pub(super) fn has_query_pages(&self) -> bool {
        self.source.engine.is_sql()
            && matches!(self.operation, Operation::Query(_))
            && self.execution.active().is_some_and(|result| {
                result.statement.origin.matches(self)
                    && (result.page.next.is_some() || result.offset > 0)
            })
    }

    pub(super) fn turn_query_page(
        &mut self,
        next: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.has_query_pages()
            || self.stale_result(cx)
            || self.has_drafts()
            || self.execution.manual()
            || self.running.is_some()
            || self.exporting.is_some()
            || !self.check_target(cx)
        {
            return;
        }
        let Some(index) = self.execution.current else {
            return;
        };
        let Some(result) = self.execution.results.get(index) else {
            return;
        };
        let sql = &result.statement.sql;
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
        self.execution.begin_query(cx);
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
                view.execution.end_query(cx);
                if !view.target_active(cx)
                    || view.execution.current != Some(index)
                    || view.stale_result(cx)
                {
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
                            if result.previous.len() == 1024 {
                                result.previous.remove(0);
                            }
                            result.previous.push(result.offset);
                        } else {
                            result.previous.pop();
                        }
                        result.offset = offset;
                        result.page = Arc::new(page);
                        result.elapsed = started.elapsed().as_millis();
                        view.page = Some(result.page.clone());
                        view.elapsed = Some(result.elapsed);
                        view.selection = None;
                        view.finder = None;
                        view.detail = None;
                        view.prepare_columns(cx);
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

    pub(super) fn start_transaction(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.running.is_some()
            || self.exporting.is_some()
            || self.execution.manual()
            || self.has_drafts()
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
        let read_secret = crate::read_secret(&session, credential, cx);
        let console = self.execution.controller();
        #[cfg(test)]
        let audit = cx.global::<crate::tests::Audit>().0.clone();
        #[cfg(not(test))]
        let audit = paths::database_dir().join("database-audit.log");
        self.execution.control = true;
        self.error = None;
        self.running = Some(cx.spawn_in(window, async move |this, cx| {
            let outcome = async {
                let secret = read_secret.await?;
                Tokio::spawn_result(
                    cx,
                    async move { console.begin(session, secret, audit).await },
                )
                .await
            }
            .await;
            this.update(cx, |this, cx| this.finish_control(outcome, None, cx))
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
        if self.running.is_some()
            || !self.execution.manual()
            || self.exporting.is_some()
            || commit && (self.execution.console.interrupted() || !self.target_active(cx))
        {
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
            this.update(cx, |this, cx| {
                this.finish_control(outcome, Some(commit), cx)
            })
            .log_err();
        }));
        cx.notify();
    }

    fn finish_control(
        &mut self,
        outcome: anyhow::Result<()>,
        commit: Option<bool>,
        cx: &mut Context<Self>,
    ) {
        self.running = None;
        self.execution.control = false;
        if let Some(commit) = commit
            && !self.execution.manual()
        {
            self.execution.finish_transaction(commit, outcome.is_ok());
            self.execution.generation += 1;
        } else if commit.is_none() && outcome.is_ok() {
            self.execution.generation += 1;
        }
        self.error = outcome
            .err()
            .map(|error| ui::t(&error.to_string()).to_owned().into());
        self.execution.control_message = Some(if let Some(error) = &self.error {
            error.to_string()
        } else {
            match commit {
                Some(true) => ui::t("Committed"),
                Some(false) => ui::t("Rolled back"),
                None => ui::t("Transaction started"),
            }
            .to_owned()
        });
        self.execution.track(cx);
        cx.notify();
    }

    pub(super) fn session_badge(&self, cx: &Context<Self>) -> impl IntoElement {
        let schema = match self.source.engine {
            Engine::Sqlite => Some("main".to_owned()),
            Engine::Postgres => Some(
                self.execution
                    .console
                    .last_schema()
                    .unwrap_or_else(|| "current_schema()".to_owned()),
            ),
            _ => None,
        };
        let mut parts = vec![self.source.engine.label().to_owned()];
        parts.extend(schema);
        if let Some(id) = self
            .binding
            .as_deref()
            .copied()
            .filter(|_| self.target_active(cx))
        {
            parts.push(session_label(id));
            if !self.execution.manual() {
                parts.push(ui::t("Auto-commit").to_owned());
            }
        } else {
            parts.push(ui::t("Disconnected").to_owned());
        }
        let text = parts.join(" · ");
        h_flex()
            .id("sql-session")
            .min_w_0()
            .max_w(rems(21.))
            .overflow_hidden()
            .child(
                Label::new(text.clone())
                    .single_line()
                    .truncate()
                    .size(LabelSize::Small)
                    .color(Color::Muted),
            )
            .tooltip(Tooltip::text(format!("{} · {text}", self.target())))
    }

    pub(super) fn transaction_tools(&self, cx: &Context<Self>) -> impl IntoElement {
        let busy = self.running.is_some()
            || self.exporting.is_some()
            || self.has_drafts()
            || self.source.lists_databases();
        let manual = self.execution.manual();
        let interrupted = self.execution.console.interrupted();
        h_flex()
            .gap_1()
            .when(self.can_rebind(cx), |bar| {
                bar.child(
                    Button::new("restore-sql-session", ui::t("Reconnect console"))
                        .tooltip(Tooltip::text(ui::t(
                            "Keep this draft and start a new session without running SQL",
                        )))
                        .on_click(cx.listener(|view, _, window, cx| view.rebind(window, cx))),
                )
            })
            .when(!manual && self.target_active(cx), |bar| {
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
                    Label::new(if self.execution.console.rolled_back_on_expiry() {
                        ui::t("Rolled back")
                    } else if interrupted || !self.target_active(cx) {
                        ui::t("Interrupted")
                    } else if self.execution.console.pending_changes() {
                        ui::t("Pending commit")
                    } else {
                        ui::t("Transaction")
                    })
                    .size(LabelSize::Small)
                    .color(Color::Warning),
                )
                .child(
                    Button::new("commit-transaction", ui::t("Commit"))
                        .disabled(busy || interrupted || !self.target_active(cx))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.end_transaction(true, window, cx)
                        })),
                )
                .child(
                    Button::new(
                        "rollback-transaction",
                        if self.execution.console.rolled_back_on_expiry() {
                            ui::t("OK")
                        } else {
                            ui::t("Roll back")
                        },
                    )
                    .disabled(busy)
                    .on_click(
                        cx.listener(|this, _, window, cx| this.end_transaction(false, window, cx)),
                    ),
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
    async fn failed_or_cancelled_sql_keeps_the_last_result(cx: &mut TestAppContext) {
        let directory = tempfile::tempdir().expect("isolated database");
        let (console, cx) = sqlite_console(cx, &directory, Grant::None).await;
        console.update_in(cx, |view, window, cx| {
            view.run_script("SELECT 17".into(), window, cx)
        });
        wait(&console, cx, None);
        let original = console.read_with(cx, |view, _| view.page.clone().expect("result"));
        for cancelled in [false, true] {
            console.update_in(cx, |view, window, cx| {
                view.run_script("SELECT * FROM missing_table; SELECT 42".into(), window, cx);
                if cancelled {
                    view.stop(window, cx);
                }
            });
            wait(&console, cx, None);
            console.read_with(cx, |view, cx| {
                assert!(view.error.is_some());
                assert_eq!(view.execution.results.len(), 1);
                assert!(
                    view.page
                        .as_ref()
                        .is_some_and(|page| Arc::ptr_eq(page, &original))
                );
                assert_eq!(view.editor.read(cx).text(cx), "SELECT 1");
            });
        }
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
            let raw = match selection {
                Selection::Cell(0, 2) => serde_json::json!([["a\nb\tc"]]),
                Selection::Cell(1, 0) => serde_json::json!([[null]]),
                Selection::Cell(1, 2) => serde_json::json!([[""]]),
                Selection::Column(1) => serde_json::json!([["0012"], ["0013"]]),
                Selection::Row(0) => serde_json::json!([["-7", "0012", "a\nb\tc"]]),
                _ => unreachable!("fixture selection"),
            };
            assert_eq!(
                cx.read_from_clipboard(),
                Some(ClipboardItem::new_string_with_json_metadata(
                    expected.into(),
                    serde_json::json!({
                        "luma_grid":1, "columns":[],"rows":raw
                    })
                ))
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
            let prefix = "SELECT 'private_before_selection';\n";
            cx.focus(&editor);
            editor.update_in(cx, |editor, window, cx| {
                editor.set_text(
                    format!("{prefix}{selection}\nSELECT 'hidden_after_selection';"),
                    window,
                    cx,
                );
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
        // The local approval header includes SQLite's path, which may start
        // with /private/tmp. Check the exact model payload independently.
        let (_, payload) = preview
            .split_once("\n@database ")
            .expect("database context");
        let context: serde_json::Value = serde_json::from_str(payload).expect("JSON preview");
        assert_eq!(
            context.get("draft").and_then(|draft| draft.as_str()),
            Some(selection)
        );
        assert!(!payload.contains("private") && !payload.contains("hidden"));
        assert!(
            !preview.contains("private_before_selection")
                && !preview.contains("hidden_after_selection")
        );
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
                view.selection = None;
                view.attach_results(window, cx);
            });
            assert!(
                !cx.has_pending_prompt(),
                "An empty selection must not expand to a full-page sample"
            );
            console.update_in(cx, |view, window, cx| {
                view.select(Selection::Row(0), false, window, cx);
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
