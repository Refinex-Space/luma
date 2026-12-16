use super::{DatabasePanel, connection_target, read_secret};
use anyhow::{Result, anyhow, ensure};
use database_core::{
    Risk, Session, Source,
    dump::{self, Progress, Script},
};
use editor::{Editor, MinimapVisibility};
use gpui::{
    DismissEvent, Entity, EventEmitter, FocusHandle, Focusable, PathPromptOptions, PromptLevel,
    Task,
};
use gpui_tokio::Tokio;
use std::{path::PathBuf, sync::Arc, time::Duration};
use ui::{SpinnerLabel, Tooltip, prelude::*, t};
use util::ResultExt as _;
use workspace::{DismissDecision, ModalView};
use zeroize::Zeroizing;

const PAGE: usize = 32;

#[derive(Clone)]
enum Action {
    Dump(Option<String>, bool),
    Run,
}

pub(super) fn dump(
    panel: Entity<DatabasePanel>,
    source: Source,
    table: Option<String>,
    data: bool,
    window: &mut Window,
    cx: &mut App,
) {
    open(panel, source, Action::Dump(table, data), window, cx);
}

pub(super) fn run(panel: Entity<DatabasePanel>, source: Source, window: &mut Window, cx: &mut App) {
    open(panel, source, Action::Run, window, cx);
}

fn audit_path(_cx: &App) -> PathBuf {
    #[cfg(test)]
    let path = _cx.global::<crate::tests::Audit>().0.clone();
    #[cfg(not(test))]
    let path = paths::database_dir().join("database-audit.log");
    path
}

fn open(
    panel: Entity<DatabasePanel>,
    source: Source,
    action: Action,
    window: &mut Window,
    cx: &mut App,
) {
    let workspace = panel.read(cx).workspace.clone();
    window.defer(cx, move |window, cx| {
        workspace
            .update(cx, |workspace, cx| {
                if !workspace.project().read(cx).is_local() {
                    return;
                }
                let Ok((session, credential)) = panel.read(cx).admin_session(&source) else {
                    panel.update(cx, |panel, cx| {
                        panel.error(t("Data source changed or disconnected"));
                        cx.notify();
                    });
                    return;
                };
                workspace.toggle_modal(window, cx, |window, cx| {
                    let mut dialog = Dialog {
                        panel,
                        action,
                        session,
                        credential,
                        focus: cx.focus_handle(),
                        progress: Arc::default(),
                        task: None,
                        pulse: None,
                        path: None,
                        script: None,
                        preview: None,
                        offset: 0,
                        error: None,
                        status: None,
                        large_dump: false,
                    };
                    if matches!(dialog.action, Action::Run) {
                        dialog.pick(window, cx);
                    }
                    dialog
                });
            })
            .log_err();
    });
}

struct Dialog {
    panel: Entity<DatabasePanel>,
    session: Session,
    credential: bool,
    focus: FocusHandle,
    action: Action,
    progress: Arc<Progress>,
    task: Option<Task<()>>,
    pulse: Option<Task<()>>,
    path: Option<PathBuf>,
    script: Option<Script>,
    preview: Option<Entity<Editor>>,
    offset: usize,
    error: Option<String>,
    status: Option<String>,
    large_dump: bool,
}

impl Drop for Dialog {
    fn drop(&mut self) {
        self.progress.cancel();
        self.session.close();
    }
}

impl Dialog {
    fn pick(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.task.is_some() {
            return;
        }
        let picker = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some(t("Choose a SQL file").into()),
        });
        self.load(picker, window, cx);
    }

    fn load(
        &mut self,
        picker: futures::channel::oneshot::Receiver<Result<Option<Vec<PathBuf>>>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let session = self.session.clone();
        let audit = audit_path(cx);
        self.error = None;
        self.task = Some(cx.spawn_in(window, async move |this, cx| {
            let result: Result<_> = async {
                let Some(path) = picker.await??.and_then(|paths| paths.into_iter().next()) else {
                    return Ok(None);
                };
                let task = cx.update(|_, cx| {
                    Tokio::spawn_result(cx, Script::prepare(session, path.clone(), audit))
                })?;
                Ok(Some((path, task.await?)))
            }
            .await;
            this.update_in(cx, |this, window, cx| {
                this.task = None;
                match result {
                    Ok(None) => cx.emit(DismissEvent),
                    Ok(Some((path, script))) => {
                        this.path = Some(path);
                        this.script = Some(script);
                        this.show(0, window, cx);
                    }
                    Err(error) => this.error = Some(error_message(&error)),
                }
                cx.notify();
            })
            .log_err();
        }));
        cx.notify();
    }

    fn show(&mut self, offset: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(script) = &self.script else { return };
        let Some(text) = script.preview(offset..(offset + PAGE).min(script.statement_count()))
        else {
            return;
        };
        self.offset = offset;
        self.preview = Some(cx.new(|cx| {
            let mut editor = Editor::multi_line(window, cx);
            editor.set_show_edit_predictions(Some(false), window, cx);
            editor.set_minimap_visibility(MinimapVisibility::Disabled, window, cx);
            editor.set_show_git_diff_gutter(false, cx);
            editor.set_show_breakpoints(false, cx);
            editor.set_text(text, window, cx);
            editor.set_read_only(true);
            editor
        }));
        cx.notify();
    }

    fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.task.is_some() || self.status.is_some() {
            return;
        }
        if !self.session.active() {
            self.error = Some(t("Database session closed").into());
            cx.notify();
            return;
        }
        let mut changes = false;
        let action = self.action.clone();
        let picker = if matches!(action, Action::Dump(..)) {
            Some(
                cx.prompt_for_new_path(&std::env::home_dir().unwrap_or_default(), Some("dump.sql")),
            )
        } else {
            None
        };
        let review = if matches!(action, Action::Run) {
            let Some(script) = self.script.take() else {
                return;
            };
            changes = script.risk().changes();
            let title = if changes {
                t("Review database change")
            } else {
                t("Run SQL file")
            };
            let detail = format!(
                "{}\n{} · {} {}\n{}\n{}",
                connection_target(self.session.source()),
                self.path
                    .as_deref()
                    .and_then(|path| path.file_name())
                    .unwrap_or_default()
                    .to_string_lossy(),
                script.statement_count(),
                t("statements"),
                format_args!(
                    "{} {} · {} {} · {} {}",
                    t("Read-only"),
                    script.count(Risk::Read),
                    t("Data change"),
                    script.count(Risk::Write),
                    t("Schema change"),
                    script.count(Risk::Schema)
                ),
                if changes {
                    warning()
                } else {
                    t("Query results will not be displayed.")
                }
            );
            let prompt = window.prompt(
                if changes {
                    PromptLevel::Critical
                } else {
                    PromptLevel::Info
                },
                title,
                Some(&detail),
                &[t("Cancel"), t("Apply once")],
                cx,
            );
            Some((script, prompt))
        } else {
            None
        };
        let session = self.session.clone();
        let credential = self.credential;
        let audit = audit_path(cx);
        let progress = self.progress.clone();
        self.error = None;
        self.pulse = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(200))
                    .await;
                if this.update(cx, |_, cx| cx.notify()).is_err() {
                    break;
                }
            }
        }));
        self.task = Some(cx.spawn_in(window, async move |this, cx| {
            let mut dispatch = false;
            let result: Result<Option<String>> = async {
                let path = if let Some(picker) = picker {
                    let Some(path) = picker.await?? else {
                        return Ok(None);
                    };
                    this.update(cx, |this, cx| {
                        this.path = Some(path.clone());
                        cx.notify();
                    })?;
                    Some(path)
                } else {
                    None
                };
                let script = if let Some((script, prompt)) = review {
                    if prompt.await != Ok(1) {
                        return cx
                            .update(|_, cx| {
                                Tokio::spawn_result(
                                    cx,
                                    script.execute(Zeroizing::default(), false, progress),
                                )
                            })?
                            .await
                            .map(|_| None);
                    }
                    Some(script)
                } else {
                    None
                };
                ensure!(session.active(), "Database session closed");
                let secret = cx
                    .update(|_, cx| read_secret(&session, credential, cx))?
                    .await?;
                ensure!(session.active(), "Database session closed");
                match (action, script, path) {
                    (Action::Run, Some(script), None) => {
                        let count = script.statement_count();
                        dispatch = true;
                        cx.update(|_, cx| {
                            Tokio::spawn_result(cx, script.execute(secret, true, progress))
                        })?
                        .await?;
                        Ok(Some(format!("{} · {count}", t("SQL statements completed"))))
                    }
                    (Action::Dump(table, data), None, Some(path)) => {
                        let receipt = cx
                            .update(|_, cx| {
                                Tokio::spawn_result(
                                    cx,
                                    dump::export(
                                        session, table, data, path, audit, secret, progress,
                                    ),
                                )
                            })?
                            .await?;
                        this.update(cx, |this, _| {
                            this.large_dump = receipt.exceeds_runner_limits()
                        })?;
                        Ok(Some(format!(
                            "{} · {} {} · {} {}",
                            t("SQL file saved"),
                            receipt.tables,
                            t("tables"),
                            receipt.rows,
                            t("rows")
                        )))
                    }
                    _ => Err(anyhow!("Invalid or oversized request")),
                }
            }
            .await;
            this.update_in(cx, |this, window, cx| {
                this.task = None;
                this.pulse = None;
                if dispatch && changes && this.session.active() {
                    this.panel.update(cx, |panel, cx| {
                        panel.admin_changed(this.session.source(), false, window, cx)
                    });
                }
                match result {
                    Ok(status) => this.status = status,
                    Err(error) => {
                        let message = error_message(&error);
                        this.error = Some(if dispatch {
                            format!(
                                "{} · {}. {message}",
                                t("SQL statements completed"),
                                this.progress.completed()
                            )
                        } else {
                            message
                        });
                    }
                }
                cx.notify();
            })
            .log_err();
        }));
        cx.notify();
    }
}

fn error_message(error: &anyhow::Error) -> String {
    if let Some(error) = error.downcast_ref::<dump::StatementError>() {
        format!("{} {} · {}", t("Statement"), error.number, t(&error.reason))
    } else {
        t(&error.to_string()).to_owned()
    }
}

fn warning() -> &'static str {
    t(
        "Statements commit individually. DDL commits implicitly. Stopping or failing will not undo previous changes.",
    )
}

impl EventEmitter<DismissEvent> for Dialog {}

impl ModalView for Dialog {
    fn on_before_dismiss(&mut self, _: &mut Window, _: &mut Context<Self>) -> DismissDecision {
        DismissDecision::Dismiss(self.pulse.is_none())
    }

    fn fade_out_background(&self) -> bool {
        true
    }
}

impl Focusable for Dialog {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Render for Dialog {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let source = self.session.source();
        let target = connection_target(source);
        let busy = self.task.is_some();
        let running = self.pulse.is_some();
        let mut view = v_flex()
            .elevation_2(cx)
            .track_focus(&self.focus)
            .w((window.viewport_size().width - px(48.)).clamp(px(320.), px(680.)))
            .p_4()
            .gap_3()
            .child(
                h_flex()
                    .gap_2()
                    .child(super::connection::engine_icon(source.engine, cx))
                    .child(
                        Label::new(match self.action {
                            Action::Run => t("Run SQL file"),
                            Action::Dump(_, true) => t("Dump structure and data"),
                            Action::Dump(_, false) => t("Dump structure only"),
                        })
                        .weight(gpui::FontWeight::MEDIUM),
                    ),
            )
            .child(
                div()
                    .id("sql-target")
                    .child(Label::new(target.clone()).truncate())
                    .tooltip(Tooltip::text(target)),
            )
            .when_some(self.path.as_ref(), |view, path| {
                view.child(
                    Label::new(path.to_string_lossy().into_owned())
                        .color(Color::Muted)
                        .size(LabelSize::Small)
                        .truncate_start(),
                )
            });
        if let Action::Dump(table, _) = &self.action {
            view = view.child(Label::new(table.clone().unwrap_or_else(||t("All visible InnoDB base tables").to_owned())).weight(gpui::FontWeight::MEDIUM))
                .child(Label::new(t("Creates a new SQL file for an existing database. Excludes views, routines, triggers and events. For external restores, use UTC and utf8mb4. Enable STRICT_ALL_TABLES and NO_AUTO_VALUE_ON_ZERO to preserve zero IDs.")).size(LabelSize::Small).color(Color::Muted))
                .child(Label::new(t("The file may contain sensitive data. Store it securely.")).size(LabelSize::Small).color(Color::Warning));
        }
        if let Some(preview) = &self.preview {
            if let Some(script) = &self.script {
                let total = script.statement_count();
                let end = (self.offset + PAGE).min(total);
                let label = format!("{}–{end} / {total} {}", self.offset + 1, t("statements"));
                view = view.child(
                    h_flex()
                        .gap_2()
                        .child(Label::new(label).size(LabelSize::Small))
                        .child(div().flex_1())
                        .when(total > PAGE, |row| {
                            row.child(
                                Button::new("sql-prev", t("Previous page"))
                                    .disabled(self.offset == 0)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.show(this.offset.saturating_sub(PAGE), window, cx)
                                    })),
                            )
                            .child(
                                Button::new("sql-next", t("Next page"))
                                    .disabled(end >= total)
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.show(end, window, cx)
                                    })),
                            )
                        }),
                );
            }
            view = view.child(
                div()
                    .border_1()
                    .border_color(cx.theme().colors().border)
                    .rounded_md()
                    .overflow_hidden()
                    .h((window.viewport_size().height - px(380.)).clamp(px(100.), px(360.)))
                    .w_full()
                    .child(preview.clone()),
            );
            if self
                .script
                .as_ref()
                .is_some_and(|script| script.risk().changes())
            {
                view = view.child(
                    Label::new(warning())
                        .size(LabelSize::Small)
                        .color(Color::Warning),
                );
            }
        }
        view.when_some(self.error.clone(), |view, error| {
            view.child(Label::new(error).color(Color::Error))
        })
        .when_some(self.status.clone(), |view, status| {
            view.child(Label::new(status).color(Color::Success))
        })
        .when(self.large_dump, |view| {
            view.child(Label::new(t("This dump exceeds the built-in runner limit of 64 MiB or 250,000 statements. Restore with a compatible SQL client in UTC.")).size(LabelSize::Small).color(Color::Warning))
        })
        .child(
            h_flex()
                .gap_2()
                .w_full()
                .pt_3()
                .border_t_1()
                .border_color(cx.theme().colors().border)
                .when(busy, |row| {
                    row.child(SpinnerLabel::new()).child(
                        Label::new(if !running {
                            t("Checking SQL file…").into()
                        } else if self.progress.cancelled() {
                            t("Cancelling…").into()
                        } else {
                            format!(
                                "{} · {}",
                                match self.action {
                                    Action::Run => t("SQL statements completed"),
                                    Action::Dump(..) => t("Exporting rows"),
                                },
                                self.progress.completed()
                            )
                        })
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                    )
                })
                .child(div().flex_1())
                .when(running, |row| {
                    row.child(
                        Button::new("sql-cancel", t("Cancel"))
                            .disabled(self.progress.cancelled())
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.progress.cancel();
                                cx.notify();
                            })),
                    )
                })
                .when(!running, |row| {
                    row.child(
                        Button::new("sql-close", t("Close"))
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(DismissEvent))),
                    )
                })
                .when(
                    !busy && self.status.is_none() && self.error.is_none(),
                    |row| {
                        row.child(
                            Button::new(
                                "sql-submit",
                                match self.action {
                                    Action::Run => t("Review and run…"),
                                    Action::Dump(..) => t("Choose file…"),
                                },
                            )
                            .style(ButtonStyle::Filled)
                            .on_click(cx.listener(|this, _, window, cx| this.submit(window, cx))),
                        )
                    },
                ),
        )
    }
}

#[cfg(all(test, target_os = "macos"))]
pub(crate) fn visual(
    panel: &Entity<DatabasePanel>,
    source: &Source,
    workspace: &Entity<workspace::Workspace>,
    cx: &mut gpui::HeadlessAppContext,
    window: gpui::AnyWindowHandle,
    output: &std::path::Path,
) -> Result<()> {
    use crate::search::visual::{capture, pump};
    cx.update_window(window, |_, window, cx| {
        dump(panel.clone(), source.clone(), None, true, window, cx);
    })?;
    cx.run_until_parked();
    let dialog = workspace
        .read_with(&*cx, |workspace, cx| workspace.active_modal::<Dialog>(cx))
        .ok_or_else(|| anyhow!("SQL file dialog missing"))?;
    capture(cx, window, output, "sql-dump")?;
    let directory = tempfile::tempdir()?;
    let file = directory.path().join("orders.sql");
    std::fs::write(
        &file,
        "CREATE TABLE archive (id INT PRIMARY KEY, amount DECIMAL(12,2));\nINSERT INTO archive (id, amount) VALUES (1, 42.25);\nSELECT COUNT(*) FROM archive;",
    )?;
    let (sender, picker) = futures::channel::oneshot::channel();
    sender
        .send(Ok(Some(vec![file])))
        .map_err(|_| anyhow!("File picker closed"))?;
    cx.update_window(window, |_, window, cx| {
        dialog.update(cx, |dialog, cx| {
            dialog.action = Action::Run;
            dialog.load(picker, window, cx);
        });
    })?;
    pump(cx, |cx| dialog.read(cx).task.is_none())?;
    ensure!(
        dialog.read_with(&*cx, |dialog, _| dialog.script.is_some()),
        "Missing SQL file preview"
    );
    capture(cx, window, output, "sql-file")?;
    dialog.update(cx, |_, cx| cx.emit(DismissEvent));
    cx.run_until_parked();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Connection, Saved, add_to_workspace, tests::Audit};
    use database_core::{Engine, Grant, Page};
    use gpui::{TestAppContext, VisualTestContext};
    use uuid::Uuid;

    async fn finish(dialog: &Entity<Dialog>, cx: &mut VisualTestContext) {
        if let Some(task) = dialog.update(cx, |dialog, _| dialog.task.take()) {
            task.await;
        }
        cx.run_until_parked();
    }

    #[gpui::test]
    async fn sql_file_picker_previews_target_and_requires_single_approval(cx: &mut TestAppContext) {
        let directory = tempfile::tempdir().expect("test directory");
        let audit = directory.path().join("audit");
        let path = directory.path().join("sample.sql");
        cx.executor().allow_parking();
        cx.update(|cx| {
            let store = settings::SettingsStore::test(cx);
            cx.set_global(store);
            cx.set_global(db::AppDatabase::test_new());
            cx.set_global(Audit(audit.clone()));
            cx.set_global(zed_credentials_provider::ZedCredentialsProvider(Arc::new(
                credentials_provider::test_support::FakeCredentialsProvider::default(),
            )));
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            editor::init(cx);
            gpui_tokio::init(cx);
        });
        let project = project::Project::test(fs::FakeFs::new(cx.executor()), [], cx).await;
        let (multi, cx) = cx
            .add_window_view(|window, cx| workspace::MultiWorkspace::test_new(project, window, cx));
        let workspace = multi.read_with(cx, |multi, _| multi.workspace().clone());
        workspace.update_in(cx, add_to_workspace);
        cx.run_until_parked();
        let panel = workspace
            .read_with(cx, |workspace, cx| workspace.panel::<DatabasePanel>(cx))
            .expect("panel");
        let root = Source {
            id: Uuid::new_v4(),
            name: "SQL files".into(),
            route: Default::default(),
            engine: Engine::Mysql,
            database: String::new(),
            host: "127.0.0.1".into(),
            user: "luma".into(),
            port: 3306,
            tls: false.into(),
            ca_cert: String::new(),
            read_only: false,
            production: false,
        };
        let session = Session::new(root.clone(), Grant::Metadata);
        let source = Source {
            database: "file_target".into(),
            ..root.clone()
        };
        panel.update(cx, |panel, cx| {
            panel.sources.push(Saved {
                source: root.clone(),
                credential: false,
                group: String::new(),
            });
            panel.connections.insert(
                root.id,
                Connection {
                    columns: Default::default(),
                    revision: Uuid::new_v4(),
                    session: session.clone(),
                    page: Page::default(),
                    filter: String::new(),
                },
            );
            cx.notify();
        });
        let statement = "INSERT INTO widgets (title) VALUES ('李尧')";
        std::fs::write(&path, format!("{}{statement};", "SELECT 1;\n".repeat(PAGE)))
            .expect("temporary file");
        cx.update(|window, cx| run(panel.clone(), source.clone(), window, cx));
        cx.run_until_parked();
        let dialog = workspace
            .read_with(cx, |workspace, cx| workspace.active_modal::<Dialog>(cx))
            .expect("file dialog");
        cx.cx.simulate_path_prompt_response(|options| {
            assert!(!options.multiple && options.files && !options.directories);
            Some(vec![path.clone()])
        });
        finish(&dialog, cx).await;
        dialog.update_in(cx, |dialog, window, cx| {
            assert!(dialog.error.is_none(), "{:?}", dialog.error);
            assert_eq!(dialog.session.grant(), Grant::None);
            assert_eq!(dialog.session.configured_source(), &root);
            dialog.show(PAGE, window, cx);
            assert_eq!(
                dialog.preview.as_ref().expect("preview").read(cx).text(cx),
                statement
            );
            dialog.submit(window, cx);
        });
        let (_, detail) = cx.pending_prompt().expect("one-time confirmation");
        for expected in ["file_target", "sample.sql", "33", "DDL"] {
            assert!(detail.contains(expected), "missing {expected}");
        }
        cx.simulate_prompt_answer("Cancel");
        finish(&dialog, cx).await;
        assert!(
            std::fs::read_to_string(audit)
                .expect("audit")
                .contains("sql-file-declined")
        );
        dialog.update(cx, |_, cx| cx.emit(DismissEvent));
        cx.run_until_parked();
        cx.update(|window, cx| dump(panel, source, Some("widgets".into()), true, window, cx));
        cx.run_until_parked();
        let dialog = workspace
            .read_with(cx, |workspace, cx| workspace.active_modal::<Dialog>(cx))
            .expect("dump dialog");
        session.close();
        dialog.update_in(cx, |dialog, window, cx| {
            dialog.submit(window, cx);
            assert_eq!(dialog.error.as_deref(), Some(t("Database session closed")));
            assert!(dialog.task.is_none());
        });
    }
}
