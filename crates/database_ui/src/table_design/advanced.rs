use super::*;
use database_core::TableEdit;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Mode {
    Type,
    Require,
    Allow,
    SetDefault,
    DropDefault,
    Primary,
    Unique,
    Foreign,
    Check,
    Drop,
}

impl Mode {
    fn title(self) -> &'static str {
        match self {
            Self::Type => t("Change data type"),
            Self::Require => t("Require a value"),
            Self::Allow => t("Allow NULL"),
            Self::SetDefault => t("Set default"),
            Self::DropDefault => t("Drop default"),
            Self::Primary => t("Primary key"),
            Self::Unique => t("Unique constraint"),
            Self::Foreign => t("Foreign key"),
            Self::Check => t("Check constraint"),
            Self::Drop => t("Drop constraint"),
        }
    }
    fn field(self, engine: Engine) -> Option<&'static str> {
        match self {
            Self::Type => Some(t("New type")),
            Self::SetDefault => Some(t("Default value")),
            Self::Primary if matches!(engine, Engine::Mysql | Engine::Mariadb) => None,
            Self::Primary | Self::Unique | Self::Foreign | Self::Check => {
                Some(t("Constraint name"))
            }
            _ => None,
        }
    }
}

fn constraint_label((kind, name): &(ConstraintKind, String)) -> String {
    let label = match kind {
        ConstraintKind::Check => Mode::Check,
        ConstraintKind::Primary => Mode::Primary,
        ConstraintKind::Unique => Mode::Unique,
        ConstraintKind::Foreign => Mode::Foreign,
    }
    .title();
    format!("{label} · {name}")
}

impl TableDesign {
    pub(super) fn ordered_selection(&self) -> bool {
        self.draft.change == Change::Index
            || self.draft.change == Change::Constraints
                && matches!(self.mode, Mode::Primary | Mode::Unique | Mode::Foreign)
    }

    fn edit(&self, cx: &App) -> Result<TableEdit> {
        let structure = self
            .structure
            .as_ref()
            .context("Table metadata is incomplete")?;
        let columns = self
            .draft
            .columns
            .iter()
            .map(|&index| {
                structure
                    .column(index)
                    .map(str::to_owned)
                    .context("Select a column")
            })
            .collect::<Result<Vec<_>>>()?;
        let column = || columns.first().cloned().context("Select a column");
        let name = self.name.read(cx).text(cx);
        Ok(match self.mode {
            Mode::Type => TableEdit::Type {
                column: column()?,
                data_type: name,
            },
            Mode::Require | Mode::Allow => TableEdit::Nullable {
                column: column()?,
                nullable: self.mode == Mode::Allow,
            },
            Mode::SetDefault | Mode::DropDefault => TableEdit::SetDefault {
                column: column()?,
                value: (self.mode == Mode::SetDefault).then_some(name),
            },
            Mode::Primary => TableEdit::Primary { name, columns },
            Mode::Unique => TableEdit::Unique { name, columns },
            Mode::Foreign => TableEdit::Foreign {
                name,
                columns,
                table: self.target_table.read(cx).text(cx),
                targets: self
                    .target_columns
                    .read(cx)
                    .text(cx)
                    .split(',')
                    .map(|name| name.trim().to_owned())
                    .collect(),
                on_update: self.on_update,
                on_delete: self.on_delete,
            },
            Mode::Check => TableEdit::Check {
                name,
                expression: self.default.read(cx).text(cx),
            },
            Mode::Drop => {
                let (kind, name) = self
                    .drop_constraint
                    .clone()
                    .context("Select an existing constraint")?;
                TableEdit::Drop { kind, name }
            }
        })
    }

    fn prepare_edit(
        &mut self,
        edit: TableEdit,
        parent: Option<&Page>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<()> {
        let (session, _) = self.check(cx)?;
        let structure = self
            .structure
            .as_ref()
            .context("Table metadata is incomplete")?;
        let operation = session.plan_table_edit(&self.table, &structure.page, edit, parent)?;
        let Operation::TableDesign(plan) = &operation else {
            anyhow::bail!("Invalid schema change");
        };
        self.preview = Some(Preview {
            sql: plan.preview().to_owned(),
            operation: Some(operation),
            table: self.table.clone(),
            column: if self.draft.change == Change::Modify {
                self.cursor
                    .and_then(|index| structure.column(index))
                    .map(str::to_owned)
            } else {
                None
            },
        });
        self.focus.focus(window, cx);
        self.status = None;
        cx.notify();
        Ok(())
    }

    pub(super) fn preview_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let result = self.edit(cx).and_then(|edit| {
            if let TableEdit::Foreign { table, .. } = &edit {
                identifier(self.source.engine, table)?;
                let parent = self.run(Operation::Describe(table.clone()), window, cx);
                self.status = None;
                self.task = Some(cx.spawn_in(window, async move |this, cx| {
                    let result = parent.await;
                    this.update_in(cx, |this, window, cx| {
                        this.task = None;
                        if let Err(error) =
                            result.and_then(|page| this.prepare_edit(edit, Some(&page), window, cx))
                        {
                            this.error(error, cx);
                        }
                    })
                    .log_err();
                }));
                cx.notify();
                Ok(())
            } else {
                self.prepare_edit(edit, None, window, cx)
            }
        });
        if let Err(error) = result {
            self.error(error, cx);
        }
    }

    fn edit_menu(&self, cx: &Context<Self>) -> impl IntoElement {
        let target = cx.weak_entity();
        let options = if self.draft.change == Change::Modify {
            [
                Mode::Type,
                Mode::Require,
                Mode::Allow,
                Mode::SetDefault,
                Mode::DropDefault,
            ]
        } else {
            [
                Mode::Primary,
                Mode::Unique,
                Mode::Foreign,
                Mode::Check,
                Mode::Drop,
            ]
        };
        PopoverMenu::new("table-edit-mode")
            .trigger(
                Button::new("table-mode", self.mode.title())
                    .end_icon(Icon::new(IconName::ChevronDown)),
            )
            .menu(move |window, cx| {
                Some(ContextMenu::build(window, cx, |mut menu, _, _| {
                    for option in options {
                        let target = target.clone();
                        menu = menu.entry(option.title(), None, move |window, cx| {
                            target
                                .update(cx, |this, cx| {
                                    this.start(this.draft.change, window, cx);
                                    this.mode = option;
                                    if option.field(this.source.engine).is_some() {
                                        this.name.focus_handle(cx).focus(window, cx);
                                    } else {
                                        this.focus.focus(window, cx);
                                    }
                                    cx.notify();
                                })
                                .log_err();
                        });
                    }
                    menu
                }))
            })
    }

    fn reference_menu(&self, update: bool, cx: &Context<Self>) -> impl IntoElement {
        let label = if update {
            t("On update")
        } else {
            t("On delete")
        };
        let action = if update {
            self.on_update
        } else {
            self.on_delete
        };
        let target = cx.weak_entity();
        let has_default = matches!(self.source.engine, Engine::Postgres | Engine::Sqlite);
        h_flex()
            .gap_1()
            .child(Label::new(label).size(LabelSize::Small))
            .child(
                PopoverMenu::new(label)
                    .trigger(
                        Button::new(if update { "on-update" } else { "on-delete" }, action.sql())
                            .end_icon(Icon::new(IconName::ChevronDown)),
                    )
                    .menu(move |window, cx| {
                        Some(ContextMenu::build(window, cx, |mut menu, _, _| {
                            for item in [
                                ReferenceAction::NoAction,
                                ReferenceAction::Restrict,
                                ReferenceAction::Cascade,
                                ReferenceAction::SetNull,
                                ReferenceAction::SetDefault,
                            ] {
                                if !has_default && item == ReferenceAction::SetDefault {
                                    continue;
                                }
                                let target = target.clone();
                                menu = menu.entry(item.sql(), None, move |_, cx| {
                                    target
                                        .update(cx, |this, cx| {
                                            if update {
                                                this.on_update = item;
                                            } else {
                                                this.on_delete = item;
                                            }
                                            cx.notify();
                                        })
                                        .log_err();
                                });
                            }
                            menu
                        }))
                    }),
            )
    }

    fn drop_menu(&self, structure: &Structure, cx: &Context<Self>) -> impl IntoElement {
        let options = structure.page.table_constraints(self.source.engine);
        let target = cx.weak_entity();
        let label = if options.is_empty() {
            t("No removable constraints").to_owned()
        } else {
            self.drop_constraint
                .as_ref()
                .map(constraint_label)
                .unwrap_or_else(|| t("Select an existing constraint").to_owned())
        };
        PopoverMenu::new("remove-constraint")
            .trigger(
                Button::new("remove-name", label)
                    .disabled(options.is_empty())
                    .end_icon(Icon::new(IconName::ChevronDown)),
            )
            .menu(move |window, cx| {
                Some(ContextMenu::build(window, cx, |mut menu, _, _| {
                    for option in &options {
                        let target = target.clone();
                        let item = option.clone();
                        menu = menu.entry(constraint_label(option), None, move |_, cx| {
                            target
                                .update(cx, |this, cx| {
                                    this.drop_constraint = Some(item.clone());
                                    cx.notify();
                                })
                                .log_err();
                        });
                    }
                    menu
                }))
            })
    }

    pub(super) fn advanced_form(
        &self,
        structure: &Structure,
        selected: Vec<&str>,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let needs_column = !matches!(self.mode, Mode::Check | Mode::Drop);
        let field = |label: &'static str, editor: &Entity<Editor>| {
            h_flex()
                .min_w(rems(13.))
                .flex_1()
                .gap_1()
                .child(Label::new(label).size(LabelSize::Small))
                .child(input(editor, cx))
        };
        v_flex()
            .w_full()
            .gap_2()
            .child(
                h_flex()
                    .w_full()
                    .gap_2()
                    .flex_wrap()
                    .child(self.edit_menu(cx))
                    .when(needs_column, |bar| {
                        let label = if selected.is_empty() {
                            t("Select a column").into()
                        } else {
                            selected.join(" → ")
                        };
                        bar.child(Label::new(label).color(Color::Accent).truncate())
                            .when(self.ordered_selection(), |bar| {
                                bar.child(
                                    Label::new(t("Select key columns in order"))
                                        .size(LabelSize::Small)
                                        .color(Color::Muted),
                                )
                            })
                    })
                    .when(self.mode == Mode::Drop, |bar| {
                        bar.child(self.drop_menu(structure, cx))
                    }),
            )
            .when(self.mode == Mode::Type, |form| {
                form.child(
                    Label::new(t("Type and size, e.g. VARCHAR(100) or DECIMAL(12,2)"))
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                )
            })
            .when(self.mode == Mode::Foreign, |form| {
                form.child(
                    h_flex()
                        .w_full()
                        .flex_wrap()
                        .gap_2()
                        .child(field(t("Referenced table"), &self.target_table))
                        .child(field(t("Columns, comma separated"), &self.target_columns)),
                )
                .child(
                    h_flex()
                        .w_full()
                        .flex_wrap()
                        .gap_2()
                        .child(self.reference_menu(true, cx))
                        .child(self.reference_menu(false, cx)),
                )
                .when(matches!(self.on_delete, ReferenceAction::Cascade), |form| {
                    form.child(
                        Label::new(t(
                            "Deleting a referenced row will also delete matching rows here.",
                        ))
                        .color(Color::Warning),
                    )
                })
            })
            .when(self.mode == Mode::Check, |form| {
                form.child(field(t("CHECK expression"), &self.default))
            })
            .child(
                h_flex()
                    .w_full()
                    .gap_2()
                    .flex_wrap()
                    .when_some(self.mode.field(self.source.engine), |bar, label| {
                        bar.child(field(label, &self.name))
                    })
                    .when(self.mode == Mode::Drop, |bar| {
                        bar.child(
                            Label::new(t("Removing this constraint stops enforcing it."))
                                .color(Color::Warning),
                        )
                    })
                    .child(
                        Button::new("preview-schema", t("Preview SQL"))
                            .style(ButtonStyle::Filled)
                            .color(Color::Default)
                            .disabled(
                                needs_column && selected.is_empty()
                                    || self.mode == Mode::Drop && self.drop_constraint.is_none(),
                            )
                            .on_click(cx.listener(|this, _, window, cx| this.preview(window, cx))),
                    ),
            )
    }
}
