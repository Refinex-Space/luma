use super::*;
use ui::{Checkbox, LabelSize};

struct TableExport {
    focus: FocusHandle,
    table: String,
    session: Session,
    credential: bool,
    columns: Vec<(String, bool)>,
    choice: usize,
    error: Option<String>,
    count: Option<u64>,
    progress: Option<Progress>,
    loading: bool,
}

impl DatabasePanel {
    pub(crate) fn export_table(
        panel: Entity<Self>,
        source: Source,
        table: String,
        window: &mut Window,
        cx: &mut App,
    ) {
        let workspace = panel.read(cx).workspace.clone();
        window.defer(cx, move |window, cx| {
            let Ok((session, credential)) = panel.read(cx).tree_session(&source) else {
                panel.update(cx, |panel, cx| {
                    panel.error(t(STALE));
                    cx.notify();
                });
                return;
            };
            workspace
                .update(cx, |workspace, cx| {
                    workspace.toggle_modal(window, cx, |window, cx| {
                        let metadata = Self::execute(
                            session.clone(),
                            credential,
                            None,
                            Operation::Describe(table.clone()),
                            Actor::User,
                            false,
                            window,
                            cx,
                        );
                        cx.spawn(async move |view: WeakEntity<TableExport>, cx| {
                            let result = metadata.await;
                            view.update(cx, |view, cx| {
                                view.loading = false;
                                match result {
                                    Ok(page) if !page.truncated && page.next.is_none() => {
                                        view.columns = page
                                            .rows
                                            .into_iter()
                                            .filter_map(|row| {
                                                let mut values = row.into_iter();
                                                (values.next()?? == "column")
                                                    .then_some((values.next()??, true))
                                            })
                                            .collect();
                                        if view.columns.is_empty() {
                                            view.error =
                                                Some(t("Table metadata is incomplete").into());
                                        }
                                    }
                                    Ok(_) => {
                                        view.error = Some(t("Table metadata is incomplete").into())
                                    }
                                    Err(error) => view.error = Some(t(&error.to_string()).into()),
                                }
                                cx.notify();
                            })
                            .log_err();
                        })
                        .detach();
                        TableExport {
                            focus: cx.focus_handle(),
                            table,
                            session,
                            credential,
                            columns: Vec::new(),
                            choice: 0,
                            error: None,
                            count: None,
                            loading: true,
                            progress: None,
                        }
                    });
                })
                .log_err();
        });
    }
}

impl TableExport {
    fn save(&mut self, cx: &mut Context<Self>) {
        if self.progress.is_some() || self.loading {
            return;
        }
        let columns = self
            .columns
            .iter()
            .filter_map(|(name, selected)| selected.then_some(name.clone()))
            .collect::<Vec<_>>();
        if columns.is_empty() {
            return;
        }
        let engine = self.session.source().engine;
        let operation = if columns.len() == self.columns.len() {
            Operation::Browse {
                object: self.table.clone(),
                offset: 0,
            }
        } else {
            let query = || -> TransferResult<_> {
                let names = columns
                    .iter()
                    .map(|name| identifier(name, engine))
                    .collect::<TransferResult<Vec<_>>>()?;
                Ok(Operation::Query(format!(
                    "SELECT {} FROM {}",
                    names.join(", "),
                    identifier(&self.table, engine)?
                )))
            };
            match query() {
                Ok(operation) => operation,
                Err(error) => {
                    self.error = Some(error.into());
                    cx.notify();
                    return;
                }
            }
        };
        let format = match self.choice {
            0 => Format::Csv,
            1 => Format::Json,
            _ => Format::Insert(self.table.clone()),
        };
        let prompt = cx.prompt_for_new_path(
            &std::env::home_dir().unwrap_or_default(),
            Some(file_name(&format)),
        );
        let progress = Progress::start(cx);
        let signal = progress.signal.clone();
        self.progress = Some(progress);
        self.error = None;
        self.count = None;
        #[cfg(test)]
        let audit = cx.global::<crate::tests::Audit>().0.clone();
        #[cfg(not(test))]
        let audit = paths::database_dir().join("database-audit.log");
        let session = self.session.clone();
        let export = FileExport {
            page: Arc::new(Page {
                columns,
                ..Page::default()
            }),
            session: session.clone(),
            operation,
            format,
            signal: signal.clone(),
            audit,
            credential: self.credential,
        };
        cx.spawn(async move |view, cx| {
            let result = async {
                let Some(path) = prompt
                    .await
                    .map_err(|_| t(FAILED))?
                    .map_err(|_| t(FAILED))?
                else {
                    return Ok(None);
                };
                export
                    .save(path, |_| signal.check(&session), cx)
                    .await
                    .map(Some)
            }
            .await;
            view.update(cx, |view, cx| {
                view.progress = None;
                match result {
                    Ok(count) => view.count = count,
                    Err(error) => view.error = Some(error.into()),
                }
                cx.notify();
            })
            .log_err();
        })
        .detach();
        cx.notify();
    }
}

impl workspace::ModalView for TableExport {
    fn fade_out_background(&self) -> bool {
        true
    }
}
impl EventEmitter<DismissEvent> for TableExport {}
impl Focusable for TableExport {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}
impl Render for TableExport {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let busy = self.progress.is_some();
        let mut formats = h_flex().gap_1();
        for (index, format) in [t("CSV"), t("JSON array"), t("SQL INSERT")]
            .into_iter()
            .enumerate()
        {
            formats = formats.child(
                Button::new(("table-export-format", index), format)
                    .disabled(busy)
                    .toggle_state(self.choice == index)
                    .selected_style(ButtonStyle::Filled)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.choice = index;
                        cx.notify();
                    })),
            );
        }
        let selected = self
            .columns
            .iter()
            .filter(|(_, selected)| *selected)
            .count();
        let all = selected == self.columns.len();
        let mut columns = v_flex()
            .gap_1()
            .id("export-columns")
            .max_h(window.viewport_size().height * 0.34)
            .overflow_y_scroll();
        for (index, (name, checked)) in self.columns.iter().enumerate() {
            columns = columns.child(
                Checkbox::new(("export-field", index), (*checked).into())
                    .label(name.clone())
                    .disabled(busy)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if let Some((_, checked)) = this.columns.get_mut(index) {
                            *checked = !*checked;
                        }
                        cx.notify();
                    })),
            );
        }
        v_flex()
            .key_context("DatabaseExport")
            .track_focus(&self.focus)
            .on_action(cx.listener(|_, _: &menu::Cancel, _, cx| cx.emit(DismissEvent)))
            .elevation_2(cx)
            .w(rems(32.))
            .max_w(window.viewport_size().width - px(24.))
            .p_3()
            .gap_2()
            .child(
                Label::new(format!("{} · {}", t("Export table"), self.table))
                    .weight(gpui::FontWeight::MEDIUM)
                    .truncate(),
            )
            .child(
                Label::new(crate::connection_target(self.session.source()))
                    .size(LabelSize::Small)
                    .color(Color::Muted)
                    .truncate_middle(),
            )
            .child(formats)
            .when(self.loading, |view| view.child(SpinnerLabel::new()))
            .when(!self.columns.is_empty(), |view| {
                view.child(
                    h_flex()
                        .justify_between()
                        .child(
                            Label::new(format!(
                                "{} {selected}/{}",
                                t("Columns"),
                                self.columns.len()
                            ))
                            .size(LabelSize::Small),
                        )
                        .child(
                            Button::new(
                                "all-fields",
                                if all {
                                    t("Deselect all")
                                } else {
                                    t("Select all")
                                },
                            )
                            .disabled(busy)
                            .on_click(cx.listener(
                                move |this, _, _, cx| {
                                    for (_, enabled) in &mut this.columns {
                                        *enabled = !all;
                                    }
                                    cx.notify();
                                },
                            )),
                        ),
                )
                .child(columns)
            })
            .child(
                Label::new(t("This will read every row using a separate connection."))
                    .size(LabelSize::Small)
                    .color(Color::Muted),
            )
            .when_some(self.error.as_ref(), |view, error| {
                view.child(Label::new(error.clone()).color(Color::Error))
            })
            .when_some(self.count, |view, count| {
                view.child(
                    Label::new(format!("{} · {count}", t("Rows exported"))).color(Color::Success),
                )
            })
            .child(
                h_flex()
                    .gap_1()
                    .when_some(self.progress.as_ref(), |row, job| {
                        row.child(SpinnerLabel::new()).child(Label::new(format!(
                            "{} · {}",
                            t("Exporting rows"),
                            job.signal.rows.load(Ordering::Acquire)
                        )))
                    })
                    .child(div().flex_1())
                    .child(
                        Button::new(
                            "close-export",
                            if busy { t("Cancel export") } else { t("Close") },
                        )
                        .on_click(cx.listener(|this, _, _, cx| {
                            if let Some(job) = &this.progress {
                                job.cancel();
                            } else {
                                cx.emit(DismissEvent);
                            }
                        })),
                    )
                    .child(
                        Button::new("save-export", t("Choose destination…"))
                            .style(ButtonStyle::Filled)
                            .disabled(busy || selected == 0 || !self.session.active())
                            .on_click(cx.listener(|this, _, _, cx| this.save(cx))),
                    ),
            )
    }
}

#[cfg(all(test, target_os = "macos"))]
impl DatabasePanel {
    pub(crate) fn visual_export(
        panel: &Entity<Self>,
        source: &Source,
        workspace: &Entity<workspace::Workspace>,
        cx: &mut gpui::HeadlessAppContext,
        window: gpui::AnyWindowHandle,
        output: &std::path::Path,
    ) -> anyhow::Result<()> {
        use crate::search::visual::{capture, pump};
        cx.update_window(window, |_, window, cx| {
            Self::export_table(panel.clone(), source.clone(), "orders".into(), window, cx)
        })?;
        pump(cx, |cx| {
            workspace
                .read(cx)
                .active_modal::<TableExport>(cx)
                .is_some_and(|dialog| !dialog.read(cx).loading)
        })?;
        let dialog = workspace
            .read_with(&*cx, |workspace, cx| {
                workspace.active_modal::<TableExport>(cx)
            })
            .ok_or_else(|| anyhow::anyhow!("missing export dialog"))?;
        anyhow::ensure!(
            dialog.read_with(&*cx, |view, _| view.columns.len()) == 3,
            "Missing export columns"
        );
        capture(cx, window, output, "export-wizard")?;
        dialog.update(cx, |_, cx| cx.emit(DismissEvent));
        cx.run_until_parked();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::console::execution::tests::{sqlite_console, wait};

    #[gpui::test]
    async fn table_wizard_exports_only_checked_columns(cx: &mut gpui::TestAppContext) {
        let dir = tempfile::tempdir().expect("fixture");
        let (console, cx) = sqlite_console(cx, &dir, database_core::Grant::None).await;
        let (panel, source) =
            console.read_with(cx, |view, _| (view.panel.clone(), view.source.clone()));
        let workspace = panel
            .read_with(cx, |panel, _| panel.workspace.upgrade())
            .expect("workspace");
        for statement in [
            "CREATE TABLE address(id INTEGER PRIMARY KEY, city TEXT)",
            "INSERT INTO address VALUES (42, 'Chengdu')",
        ] {
            console.update_in(cx, |view, window, cx| {
                view.run_script(statement.to_owned(), window, cx)
            });
            wait(&console, cx, Some((statement, "Apply once")));
            wait(&console, cx, None);
        }
        cx.update(|window, cx| {
            DatabasePanel::export_table(panel, source, "address".into(), window, cx)
        });
        cx.run_until_parked();
        let wizard = workspace
            .read_with(cx, |workspace, cx| {
                workspace.active_modal::<TableExport>(cx)
            })
            .expect("table export wizard");
        let deadline = Instant::now() + Duration::from_secs(15);
        let settled = |cx: &mut gpui::VisualTestContext| {
            while wizard.read_with(cx, |view, _| view.loading || view.progress.is_some()) {
                cx.run_until_parked();
                assert!(Instant::now() < deadline);
                std::thread::yield_now();
            }
        };
        settled(cx);
        wizard.update(cx, |view, cx| {
            assert_eq!(view.columns.len(), 2, "{:?}", view.error);
            let field = view
                .columns
                .iter_mut()
                .find(|(name, _)| name == "id")
                .expect("ID column");
            field.1 = false;
            view.choice = 1;
            view.save(cx);
        });
        let file = dir.path().join("result.json");
        cx.simulate_new_path_selection(|_| Some(file.clone()));
        settled(cx);
        wizard.read_with(cx, |view, _| {
            assert_eq!(view.count, Some(1), "{:?}", view.error)
        });
        let data: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&file).expect("file")).expect("JSON");
        assert_eq!(data, serde_json::json!([{"city":"Chengdu"}]));
    }
}
