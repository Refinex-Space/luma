use super::*;

pub(super) struct Draft {
    page: Arc<Page>,
    row: usize,
    column: String,
    value: Entity<Editor>,
    null: bool,
}

fn editable(page: &Page) -> bool {
    page.editable && !page.truncated && !page.rows.is_empty()
}

fn original_row(page: &Page, row: usize) -> Option<Vec<(String, Option<String>)>> {
    let cells = page.rows.get(row)?;
    if !editable(page) || cells.is_empty() || cells.len() != page.columns.len() {
        return None;
    }
    Some(
        page.columns
            .iter()
            .cloned()
            .zip(cells.iter().cloned())
            .collect(),
    )
}

impl Console {
    pub(super) fn read_only_reason(&self, page: &Page) -> Option<&'static str> {
        if !self.source.engine.is_sql()
            || !matches!(self.operation, Operation::Browse { .. })
            || page.rows.is_empty()
            || self.can_edit()
            || self.exporting.is_some()
            || self.execution.manual()
        {
            return None;
        }
        Some(if self.source.production || self.source.read_only {
            ui::t("This data source is read-only")
        } else if page.truncated {
            ui::t("Clipped values cannot be used to verify edits.")
        } else {
            ui::t(
                "Grid editing requires a base table with a primary key, supported columns and verifiable original values.",
            )
        })
    }

    pub(super) fn can_edit(&self) -> bool {
        self.source.engine.is_sql()
            && self.exporting.is_none()
            && !self.execution.manual()
            && !self.source.read_only
            && !self.source.production
            && matches!(self.operation, Operation::Browse { .. })
            && self.page.as_deref().is_some_and(editable)
    }

    pub(super) fn edit_cell(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.can_edit()
            || !self.check_target(cx)
            || self.running.is_some()
            || self.edit.is_some()
        {
            return;
        }
        let (Some(page), Some(Selection::Cell(row, column))) = (&self.page, self.selection) else {
            return;
        };
        let (Some(name), Some(cell)) = (
            page.columns.get(column),
            page.rows.get(row).and_then(|values| values.get(column)),
        ) else {
            return;
        };
        let buffer = cx.new(|cx| Buffer::local(cell.clone().unwrap_or_default(), cx));
        let value = cx.new(|cx| {
            let mut editor = Editor::for_buffer(buffer, None, window, cx);
            editor.set_show_edit_predictions(Some(false), window, cx);
            editor.set_minimap_visibility(MinimapVisibility::Disabled, window, cx);
            editor.set_show_gutter(false, cx);
            editor.set_soft_wrap();
            editor
        });
        if cell.is_some() {
            value.focus_handle(cx).focus(window, cx);
        } else {
            self.focus_handle(cx).focus(window, cx);
        }
        self.detail = None;
        self.finder = None;
        self.error = None;
        self.edit = Some(Draft {
            page: page.clone(),
            row,
            column: name.clone(),
            value,
            null: cell.is_none(),
        });
        cx.notify();
    }

    pub(super) fn submit_edit(
        &mut self,
        delete: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.can_edit()
            || !self.check_target(cx)
            || self.running.is_some()
            || self.edit.is_some() == delete
        {
            return;
        }
        let (
            Operation::Browse { object, .. },
            Some(page),
            Some(Selection::Cell(row, _) | Selection::Row(row)),
        ) = (&self.operation, &self.page, self.selection)
        else {
            return;
        };
        if let Some(edit) = &self.edit
            && (!Arc::ptr_eq(page, &edit.page)
                || row != edit.row
                || !matches!(self.selection, Some(Selection::Cell(_, index)) if page.columns.get(index) == Some(&edit.column)))
        {
            self.error = Some(ui::t("Row changed. Refresh before editing again.").into());
            cx.notify();
            return;
        }
        let Some(original) = original_row(page, row) else {
            return;
        };
        let (column, value) = if let Some(edit) = &self.edit {
            if !edit.null && edit.value.read(cx).buffer().read(cx).len(cx).0 > MAX_CELL {
                self.error = Some(ui::t("Request exceeds the 16 KiB limit").into());
                cx.notify();
                return;
            }
            let value = (!edit.null).then(|| edit.value.read(cx).text(cx));
            if original
                .iter()
                .any(|(name, old)| name == &edit.column && old == &value)
            {
                self.error = Some(ui::t("No changes").into());
                cx.notify();
                return;
            }
            (Some(edit.column.clone()), value)
        } else {
            (None, None)
        };
        let operation = Operation::Edit {
            object: object.clone(),
            original,
            column,
            value,
        };
        self.error = None;
        let task = DatabasePanel::run(
            self.panel.clone(),
            self.source.clone(),
            operation,
            window,
            cx,
        );
        self.running = Some(cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            this.update_in(cx, |this, window, cx| {
                this.running = None;
                match result {
                    Ok(page) if page.affected == 1 => {
                        this.edit = None;
                        this.focus_handle(cx).focus(window, cx);
                        this.refresh_rows(window, cx);
                    }
                    Ok(_) => {
                        this.error =
                            Some(ui::t("Row changed. Refresh before editing again.").into())
                    }
                    Err(error) => this.error = Some(ui::t(&error.to_string()).to_owned().into()),
                }
                cx.notify();
            })
            .log_err();
        }));
        cx.notify();
    }

    pub(super) fn edit_bar(&self, draft: &Draft, cx: &Context<Self>) -> impl IntoElement {
        let busy = self.running.is_some();
        let position = match &self.operation {
            Operation::Browse { object, offset } => format!(
                "#{}  ·  {object}.{}",
                offset.saturating_add(draft.row as u64 + 1),
                draft.column
            ),
            _ => draft.column.clone(),
        };
        h_flex()
            .w_full()
            .flex_none()
            .py_1()
            .px_2()
            .gap_2()
            .border_y_1()
            .border_color(cx.theme().colors().border)
            .bg(cx.theme().colors().panel_background)
            .child(
                Icon::new(IconName::Pencil)
                    .color(Color::Muted)
                    .size(IconSize::Small),
            )
            .child(Label::new(position).buffer_font(cx).truncate().flex_1())
            .child(
                ui::Checkbox::new("make-null", draft.null.into())
                    .label("NULL")
                    .disabled(busy)
                    .on_click(cx.listener(|this, _, window, cx| {
                        if let Some(edit) = &mut this.edit {
                            edit.null = !edit.null;
                            if !edit.null {
                                edit.value.focus_handle(cx).focus(window, cx);
                            }
                            cx.notify();
                        }
                    })),
            )
            .child(
                Button::new("cancel-change", ui::t("Cancel"))
                    .disabled(busy)
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.edit = None;
                        this.error = None;
                        this.focus_handle(cx).focus(window, cx);
                        cx.notify();
                    })),
            )
            .child(
                Button::new("review-change", ui::t("Review change…"))
                    .disabled(busy)
                    .style(ButtonStyle::Filled)
                    .on_click(
                        cx.listener(|this, _, window, cx| this.submit_edit(false, window, cx)),
                    ),
            )
    }

    pub(super) fn edit_body(&self, draft: &Draft, cx: &App) -> impl IntoElement {
        let colors = cx.theme().colors();
        let fields = draft
            .page
            .columns
            .iter()
            .zip(draft.page.rows.get(draft.row).into_iter().flatten());
        let input = div()
            .w_full()
            .h(if draft.null { rems(2.25) } else { rems(5.5) })
            .max_h(relative(0.50))
            .min_h(rems(2.25))
            .overflow_hidden()
            .rounded_md()
            .border_1()
            .border_color(if draft.null {
                colors.border
            } else {
                colors.border_focused
            })
            .p_2()
            .when(self.running.is_some(), |view| {
                view.child(SpinnerLabel::new())
            })
            .when(self.running.is_none() && draft.null, |view| {
                view.child(Label::new("NULL").italic().color(Color::Muted))
            })
            .when(self.running.is_none() && !draft.null, |view| {
                view.child(draft.value.clone())
            });
        v_flex()
            .flex_1()
            .min_h_0()
            .overflow_hidden()
            .p_2()
            .gap_2()
            .child(input)
            .child(
                h_flex()
                    .w_full()
                    .px_2()
                    .child(
                        div().w(relative(0.33)).child(
                            Label::new(ui::t("Column"))
                                .size(LabelSize::Small)
                                .color(Color::Muted),
                        ),
                    )
                    .child(
                        Label::new(ui::t("Value"))
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                    ),
            )
            .child(
                v_flex()
                    .id("original-row")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .children(fields.map(|(name, cell)| {
                        let selected = *name == draft.column;
                        let text = match cell.as_deref() {
                            Some("") => "\"\"".to_owned(),
                            Some(value) => value
                                .replace('\n', "↵")
                                .replace('\r', "␍")
                                .replace('\t', "⇥"),
                            None => "NULL".to_owned(),
                        };
                        h_flex()
                            .w_full()
                            .flex_none()
                            .h(rems(1.9))
                            .px_2()
                            .border_t_1()
                            .border_color(colors.border_variant)
                            .when(selected, |row| row.bg(colors.text_accent.opacity(0.12)))
                            .child(
                                div()
                                    .w(relative(0.33))
                                    .flex_none()
                                    .pr_2()
                                    .overflow_hidden()
                                    .child(
                                        Label::new(name.clone()).buffer_font(cx).truncate().color(
                                            if selected {
                                                Color::Accent
                                            } else {
                                                Color::Muted
                                            },
                                        ),
                                    ),
                            )
                            .child(
                                Label::new(text)
                                    .buffer_font(cx)
                                    .single_line()
                                    .truncate()
                                    .when(cell.is_none(), |label| {
                                        label.italic().color(Color::Muted)
                                    }),
                            )
                    })),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn editing_retains_all_original_columns_and_requires_an_intact_row() {
        let mut page = Page::new(&["id", "tag", "note"]);
        page.push(vec![
            Some("1234567890123456789".into()),
            None,
            Some("".into()),
        ]);
        assert_eq!(original_row(&page, 0), None);
        page.editable = true;
        assert_eq!(
            original_row(&page, 0),
            Some(vec![
                ("id".into(), Some("1234567890123456789".into())),
                ("tag".into(), None),
                ("note".into(), Some(String::new()))
            ])
        );
        assert_eq!(original_row(&page, 1), None);
        page.truncated = true;
        assert_eq!(original_row(&page, 0), None);
        page.next = Some(1);
        assert_eq!(original_row(&page, 0), None);
        page.truncated = false;
        assert!(original_row(&page, 0).is_some());
        page.editable = false;
        assert_eq!(original_row(&page, 0), None);
        page.next = None;
        page.editable = true;
        page.columns.push("other".into());
        assert_eq!(original_row(&page, 0), None);
    }
}
