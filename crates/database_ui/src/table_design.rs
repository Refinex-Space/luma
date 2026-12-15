mod advanced;
use super::{DatabasePanel, connection::input, connection_target};
use advanced::Mode;
use anyhow::{Context as _, Result, ensure};
use database_core::{Actor, Engine, Operation, Page, Risk, Session, Source};
use database_core::{ConstraintKind, ReferenceAction};
use editor::Editor;
use gpui::{Entity, EventEmitter, FocusHandle, Focusable, KeyDownEvent, ScrollStrategy, Task};
use std::{collections::HashSet, sync::Arc};
use ui::{
    Checkbox, ColumnWidthConfig, ContextMenu, PopoverMenu, SpinnerLabel, Table,
    TableInteractionState, Tooltip, prelude::*, t,
};
use util::ResultExt as _;
use uuid::Uuid;
use workspace::item::Item;

struct Structure {
    page: Page,
    visible: Vec<usize>,
    writable: bool,
}

impl Structure {
    fn read(source: &Source, table: &str, page: Page) -> Result<Self> {
        ensure!(
            !page.truncated && page.next.is_none(),
            "Table metadata is incomplete"
        );
        let mut columns = HashSet::new();
        let mut visible = Vec::new();
        for (index, row) in page.rows.iter().enumerate() {
            let [Some(kind), Some(name), detail] = row.as_slice() else {
                anyhow::bail!("Table metadata is incomplete")
            };
            match kind.as_str() {
                "column" => {
                    ensure!(
                        !name.is_empty() && columns.insert(name) && detail.is_some(),
                        "Table metadata is incomplete"
                    );
                    visible.push(index);
                }
                "index" | "foreign key" | "constraint" | "trigger" | "default" => {
                    visible.push(index)
                }
                _ => {}
            }
        }
        ensure!(!columns.is_empty(), "Table metadata is incomplete");
        Ok(Self {
            writable: !source.read_only
                && !source.production
                && page.describes_base_table(source.engine, table),
            page,
            visible,
        })
    }

    fn entry(&self, index: usize) -> Option<(&str, &str, &str)> {
        let row = self.page.rows.get(*self.visible.get(index)?)?;
        let [Some(kind), Some(name), detail] = row.as_slice() else {
            return None;
        };
        Some((kind, name, detail.as_deref().unwrap_or_default()))
    }

    fn column(&self, index: usize) -> Option<&str> {
        let ("column", name, _) = self.entry(index)? else {
            return None;
        };
        Some(name)
    }
}

fn identifier(engine: Engine, name: &str) -> Result<String> {
    ensure!(
        !name.trim().is_empty()
            && name.trim() == name
            && name.len() <= 512
            && !name.chars().any(|ch| ch.is_control()
                || matches!(ch, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'))
            && match engine {
                Engine::Postgres => name.len() <= 63,
                Engine::Mysql | Engine::Mariadb => name.chars().count() <= 64,
                Engine::Sqlite => true,
                _ => false,
            },
        "Invalid database object name"
    );
    let delimiter = if matches!(engine, Engine::Mysql | Engine::Mariadb) {
        '`'
    } else {
        '"'
    };
    Ok(format!(
        "{delimiter}{}{delimiter}",
        name.replace(delimiter, &format!("{delimiter}{delimiter}"))
    ))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Change {
    Add,
    Rename,
    Drop,
    Index,
    RenameTable,
    Modify,
    Constraints,
}

impl Change {
    fn label(self) -> &'static str {
        match self {
            Self::Add => t("Add column"),
            Self::Rename => t("Rename column"),
            Self::Drop => t("Drop column"),
            Self::Index => t("Create index"),
            Self::RenameTable => t("Rename table"),
            Self::Modify => t("Modify column"),
            Self::Constraints => t("Constraints"),
        }
    }
}

const COLUMN_TYPES: &[&str] = &[
    "TEXT",
    "VARCHAR(255)",
    "INTEGER",
    "BIGINT",
    "REAL",
    "BOOLEAN",
    "DATE",
    "TIMESTAMP",
];

struct Draft {
    change: Change,
    columns: Vec<usize>,
    data_type: &'static str,
    required: bool,
    unique: bool,
}

impl Default for Draft {
    fn default() -> Self {
        Self {
            change: Change::Add,
            columns: Vec::new(),
            data_type: "TEXT",
            required: false,
            unique: false,
        }
    }
}

struct Preview {
    operation: Option<Operation>,
    sql: String,
    table: String,
    column: Option<String>,
}

impl Draft {
    fn preview(
        &self,
        source: &Source,
        table: &str,
        structure: &Structure,
        name: &str,
        default: &str,
    ) -> Result<Preview> {
        ensure!(
            structure.writable && !source.read_only && !source.production,
            "This data source is read-only"
        );
        let quote = |name: &str| identifier(source.engine, name);
        let target = quote(table)?;
        let mut preview = Preview {
            operation: None,
            sql: String::new(),
            table: table.to_owned(),
            column: None,
        };
        let column = |index| structure.column(index).context("Select a column");
        let selected = || {
            let [index] = self.columns.as_slice() else {
                anyhow::bail!("Select a column")
            };
            column(*index)
        };
        if matches!(self.change, Change::Add | Change::Rename) {
            ensure!(
                !(0..structure.visible.len()).any(|index| structure.column(index).is_some_and(
                    |existing| {
                        if source.engine == Engine::Postgres {
                            existing == name
                        } else {
                            existing.eq_ignore_ascii_case(name)
                        }
                    }
                )),
                "Column name already exists"
            );
            preview.column = Some(name.to_owned());
        }
        preview.sql = match self.change {
            Change::Add => {
                ensure!(
                    COLUMN_TYPES.contains(&self.data_type),
                    "Invalid column type"
                );
                let mut definition = self.data_type.to_owned();
                if self.required {
                    definition.push_str(" NOT NULL");
                }
                if !default.is_empty() {
                    ensure!(
                        default.len() <= database_core::MAX_CELL
                            && !default.chars().any(|ch| ch.is_control()
                                || matches!(ch, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')),
                        "Invalid default value"
                    );
                    let literal = match self.data_type {
                        "INTEGER" | "BIGINT" => default
                            .parse::<i64>()
                            .context("Invalid default value")?
                            .to_string(),
                        "REAL" => {
                            let number = default.parse::<f64>().context("Invalid default value")?;
                            ensure!(number.is_finite(), "Invalid default value");
                            default.to_owned()
                        }
                        "BOOLEAN" => default
                            .parse::<bool>()
                            .context("Invalid default value")?
                            .to_string()
                            .to_ascii_uppercase(),
                        _ => format!("'{}'", default.replace('\'', "''")),
                    };
                    definition.push_str(&format!(" DEFAULT {literal}"));
                }
                format!(
                    "ALTER TABLE {target} ADD COLUMN {} {definition}",
                    quote(name)?
                )
            }
            Change::Rename => format!(
                "ALTER TABLE {target} RENAME COLUMN {} TO {}",
                quote(selected()?)?,
                quote(name)?
            ),
            Change::Drop => {
                ensure!(
                    (0..structure.visible.len())
                        .filter_map(|index| structure.column(index))
                        .count()
                        > 1,
                    "Cannot drop the last column"
                );
                format!("ALTER TABLE {target} DROP COLUMN {}", quote(selected()?)?)
            }
            Change::Index => {
                ensure!(!self.columns.is_empty(), "Select a column");
                let mut unique = HashSet::new();
                let columns = self
                    .columns
                    .iter()
                    .map(|&index| {
                        ensure!(unique.insert(index), "Duplicate index column");
                        quote(column(index)?)
                    })
                    .collect::<Result<Vec<_>>>()?;
                let modifier = if self.unique { "UNIQUE " } else { "" };
                format!(
                    "CREATE {modifier}INDEX {} ON {target} ({})",
                    quote(name)?,
                    columns.join(", ")
                )
            }
            Change::Modify | Change::Constraints => anyhow::bail!("Invalid schema change"),
            Change::RenameTable => {
                ensure!(table != name, "No changes");
                preview.table = name.to_owned();
                format!("ALTER TABLE {target} RENAME TO {}", quote(name)?)
            }
        };
        ensure!(
            source.risk(&Operation::Query(preview.sql.clone()))? == Risk::Schema,
            "Invalid schema change"
        );
        Ok(preview)
    }
}

pub(super) fn open(
    panel: Entity<DatabasePanel>,
    source: Source,
    table: String,
    column: Option<String>,
    window: &mut Window,
    cx: &mut App,
) {
    window.defer(cx, move |window, cx| {
        let Some(workspace) = panel.read(cx).workspace.upgrade() else {
            return;
        };
        let Ok((session, _)) = panel.read(cx).tree_session(&source) else {
            panel.update(cx, |panel, cx| {
                panel.error(t("Data source changed or disconnected"));
                cx.notify();
            });
            return;
        };
        let item = cx.new(|cx| {
            let field = |cx: &mut App, window: &mut Window| {
                cx.new(|cx| {
                    let mut editor = Editor::single_line(window, cx);
                    editor.set_show_edit_predictions(Some(false), window, cx);
                    editor
                })
            };
            let mut view = TableDesign {
                panel,
                source,
                session_id: session.id,
                table,
                focus: cx.focus_handle(),
                interaction: cx.new(|cx| TableInteractionState::new(cx)),
                cursor: None,
                structure: None,
                draft: Draft::default(),
                name: field(cx, window),
                default: field(cx, window),
                target_table: field(cx, window),
                target_columns: field(cx, window),
                mode: Mode::Type,
                on_update: ReferenceAction::NoAction,
                on_delete: ReferenceAction::NoAction,
                drop_constraint: None,
                preview: None,
                task: None,
                status: None,
            };
            view.refresh(column, window, cx);
            view
        });
        workspace.update(cx, |workspace, cx| {
            workspace.add_item_to_active_pane(Box::new(item), None, true, window, cx);
        });
    });
}

struct TableDesign {
    panel: Entity<DatabasePanel>,
    source: Source,
    session_id: Uuid,
    table: String,
    focus: FocusHandle,
    interaction: Entity<TableInteractionState>,
    cursor: Option<usize>,
    structure: Option<Arc<Structure>>,
    draft: Draft,
    name: Entity<Editor>,
    default: Entity<Editor>,
    target_table: Entity<Editor>,
    target_columns: Entity<Editor>,
    mode: Mode,
    on_update: ReferenceAction,
    on_delete: ReferenceAction,
    drop_constraint: Option<(ConstraintKind, String)>,
    preview: Option<Preview>,
    task: Option<Task<()>>,
    status: Option<(String, Color)>,
}

impl TableDesign {
    fn check(&self, cx: &App) -> Result<(Session, bool)> {
        let (session, credential) = self.panel.read(cx).tree_session(&self.source)?;
        ensure!(session.id == self.session_id, "Database session closed");
        Ok((session, credential))
    }

    fn error(&mut self, error: anyhow::Error, cx: &mut Context<Self>) {
        self.status = Some((t(&error.to_string()).to_owned(), Color::Error));
        cx.notify();
    }

    fn run(&self, operation: Operation, window: &mut Window, cx: &mut App) -> Task<Result<Page>> {
        // A query tab can have a different session for the same database.
        let (session, credential) = match self.check(cx) {
            Ok(binding) => binding,
            Err(error) => return Task::ready(Err(error)),
        };
        DatabasePanel::execute(
            session,
            credential,
            None,
            operation,
            Actor::User,
            false,
            window,
            cx,
        )
    }

    fn refresh(&mut self, column: Option<String>, window: &mut Window, cx: &mut Context<Self>) {
        if self.task.is_some() {
            return;
        }
        self.structure = None;
        self.cursor = None;
        self.preview = None;
        self.draft = Draft::default();
        self.status = None;
        let task = self.run(Operation::Describe(self.table.clone()), window, cx);
        self.task = Some(cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            this.update_in(cx, |this, window, cx| {
                this.task = None;
                let structure = result.and_then(|page| {
                    this.check(cx)?;
                    Structure::read(&this.source, &this.table, page)
                });
                match structure {
                    Ok(structure) => {
                        let selected = column.as_deref().and_then(|name| {
                            (0..structure.visible.len())
                                .find(|&index| structure.column(index) == Some(name))
                        });
                        this.structure = Some(Arc::new(structure));
                        let status = this.status.take();
                        this.start(
                            if selected.is_some() {
                                Change::Rename
                            } else {
                                Change::Add
                            },
                            window,
                            cx,
                        );
                        if let Some(index) = selected {
                            this.select(index, cx);
                        }
                        this.status = status;
                        if selected.is_none() && column.is_some() {
                            this.status = Some((t("Stale column metadata").into(), Color::Warning));
                        }
                    }
                    Err(error) => this.error(error, cx),
                }
                cx.notify();
            })
            .log_err();
        }));
        cx.notify();
    }

    fn start(&mut self, change: Change, window: &mut Window, cx: &mut Context<Self>) {
        if self.task.is_some() || self.preview.is_some() {
            return;
        }
        self.draft.columns = self.cursor.into_iter().collect();
        self.draft.change = change;
        self.mode = if change == Change::Constraints {
            Mode::Unique
        } else {
            Mode::Type
        };
        self.drop_constraint = None;
        self.on_update = ReferenceAction::NoAction;
        self.on_delete = ReferenceAction::NoAction;
        for field in [&self.target_table, &self.target_columns] {
            field.update(cx, |editor, cx| editor.set_text("", window, cx));
        }
        self.status = None;
        self.name
            .update(cx, |editor, cx| editor.set_text("", window, cx));
        self.default
            .update(cx, |editor, cx| editor.set_text("", window, cx));
        cx.notify();
    }

    fn select(&mut self, index: usize, cx: &mut Context<Self>) {
        if self.task.is_some()
            || self.preview.is_some()
            || self
                .structure
                .as_ref()
                .and_then(|structure| structure.column(index))
                .is_none()
        {
            return;
        }
        if self.ordered_selection() {
            if let Some(position) = self
                .draft
                .columns
                .iter()
                .position(|current| *current == index)
            {
                self.draft.columns.remove(position);
            } else {
                self.draft.columns.push(index);
            }
        } else {
            self.draft.columns = vec![index];
        }
        self.status = None;
        self.move_to(index, cx);
    }

    fn move_to(&mut self, index: usize, cx: &mut Context<Self>) {
        self.cursor = Some(index);
        self.interaction
            .read(cx)
            .scroll_handle
            .scroll_to_item(index, ScrollStrategy::Nearest);
        cx.notify();
    }

    fn preview(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.task.is_some() || self.preview.is_some() {
            return;
        }
        let Some(structure) = self.structure.as_ref() else {
            return;
        };
        if matches!(self.draft.change, Change::Modify | Change::Constraints) {
            self.preview_edit(window, cx);
            return;
        }
        let result = self.check(cx).and_then(|_| {
            self.draft.preview(
                &self.source,
                &self.table,
                structure,
                &self.name.read(cx).text(cx),
                &self.default.read(cx).text(cx),
            )
        });
        match result {
            Ok(preview) => {
                self.status = None;
                self.preview = Some(preview);
                self.focus.focus(window, cx);
                cx.notify();
            }
            Err(error) => self.error(error, cx),
        }
    }

    fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.task.is_some() {
            return;
        }
        let (Some(expected), Some(preview)) = (self.structure.clone(), &self.preview) else {
            return;
        };
        let sql = preview.sql.clone();
        let operation = preview.operation.clone();
        let describe = self.run(Operation::Describe(self.table.clone()), window, cx);
        self.status = None;
        self.task = Some(cx.spawn_in(window, async move |this, cx| {
            let result = async {
                let page = describe.await?;
                let task = this.update_in(cx, |this, window, cx| {
                    let (session, credential) = this.check(cx)?;
                    ensure!(
                        expected.writable
                            && !page.truncated
                            && page.next.is_none()
                            && page.rows == expected.page.rows,
                        "Table structure changed. Refresh and preview again"
                    );
                    if let Some(operation) = operation {
                        return anyhow::Ok(this.run(operation, window, cx));
                    }
                    anyhow::Ok(DatabasePanel::run_schema_change(
                        session,
                        credential,
                        Operation::Query(sql),
                        this.table.clone(),
                        page,
                        window,
                        cx,
                    ))
                })??;
                task.await
            }
            .await;
            this.update_in(cx, |this, window, cx| {
                this.task = None;
                let Some(preview) = this.preview.take() else {
                    return;
                };
                match result.and_then(|_| this.check(cx)) {
                    Ok(_) => {
                        this.panel.update(cx, |panel, cx| {
                            panel.schema_changed(&this.source, window, cx)
                        });
                        this.table = preview.table;
                        cx.emit(());
                        this.refresh(preview.column, window, cx);
                        this.status = Some((t("Schema change applied").into(), Color::Success));
                    }
                    Err(error) => this.error(error, cx),
                }
                cx.notify();
            })
            .log_err();
        }));
        cx.notify();
    }
}

impl TableDesign {
    fn grid(&self, structure: &Arc<Structure>, cx: &mut Context<Self>) -> impl IntoElement {
        let entries = structure.clone();
        let selected = self.draft.columns.clone();
        let ordered = self.ordered_selection();
        let columns = structure.clone();
        let highlighted = selected.clone();
        let can_select = self.preview.is_none() && self.task.is_none();
        let cursor = self.cursor;
        let view = cx.weak_entity();
        Table::new(3)
            .interactable(&self.interaction)
            .width_config(ColumnWidthConfig::explicit(vec![
                relative(0.20),
                relative(0.32),
                relative(0.48),
            ]))
            .header(vec![
                Label::new(t("Kind")),
                Label::new(t("Name")),
                Label::new(t("Definition")),
            ])
            .map_row(move |(index, row), _, cx| {
                let view = view.clone();
                row.when(highlighted.contains(&index), |row| {
                    row.bg(cx.theme().colors().element_selected)
                })
                .when(cursor == Some(index), |row| {
                    row.border_l_2()
                        .border_color(cx.theme().colors().border_focused)
                })
                .when_some(columns.column(index).filter(|_| can_select), |row, name| {
                    row.cursor_pointer()
                        .role(gpui::Role::Button)
                        .aria_selected(highlighted.contains(&index))
                        .aria_label(SharedString::from(name.to_owned()))
                        .on_click(move |_, window, cx| {
                            view.update(cx, |this, cx| {
                                this.select(index, cx);
                                this.focus.focus(window, cx);
                            })
                            .log_err();
                        })
                })
                .into_any_element()
            })
            .uniform_list(
                "table-design-grid",
                structure.visible.len(),
                move |rows, _, cx| {
                    rows.filter_map(|index| {
                        let (kind, name, definition) = entries.entry(index)?;
                        let label = match kind {
                            "column" => t("Column"),
                            "index" => t("Index"),
                            "constraint" => t("Constraint"),
                            "foreign key" => t("Foreign key"),
                            "trigger" => t("Trigger"),
                            "default" => t("Default value"),
                            _ => return None,
                        };
                        let mut kind = Label::new(label).size(LabelSize::Small).color(Color::Muted);
                        if ordered
                            && let Some(position) =
                                selected.iter().position(|current| *current == index)
                        {
                            kind = Label::new(format!("{} · {label}", position + 1))
                                .size(LabelSize::Small)
                                .color(Color::Accent);
                        }
                        let cell = |id, value: &str| {
                            div()
                                .id((id, index))
                                .overflow_hidden()
                                .w_full()
                                .child(
                                    Label::new(value.to_owned())
                                        .buffer_font(cx)
                                        .single_line()
                                        .truncate(),
                                )
                                .tooltip(Tooltip::text(value.to_owned()))
                                .into_any_element()
                        };
                        Some(vec![
                            kind.into_any_element(),
                            cell("schema-name", name),
                            cell("schema-definition", definition),
                        ])
                    })
                    .collect()
                },
            )
    }

    fn column_options(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let view = cx.weak_entity();
        h_flex()
            .w_full()
            .flex_wrap()
            .gap_2()
            .child(Label::new(t("Data type")).size(LabelSize::Small))
            .child(
                PopoverMenu::new("column-type")
                    .trigger(
                        Button::new("select-column-type", self.draft.data_type)
                            .end_icon(Icon::new(IconName::ChevronDown)),
                    )
                    .menu(move |window, cx| {
                        Some(ContextMenu::build(window, cx, |mut menu, _, _| {
                            for &data_type in COLUMN_TYPES {
                                let view = view.clone();
                                menu = menu.entry(data_type, None, move |_, cx| {
                                    view.update(cx, |this, cx| {
                                        this.draft.data_type = data_type;
                                        cx.notify();
                                    })
                                    .log_err();
                                });
                            }
                            menu
                        }))
                    }),
            )
            .child(
                Checkbox::new("column-required", self.draft.required.into())
                    .label(t("Not null"))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.draft.required = !this.draft.required;
                        cx.notify();
                    })),
            )
            .child(
                h_flex()
                    .gap_2()
                    .flex_1()
                    .min_w(rems(13.))
                    .child(Label::new(t("Default value")).size(LabelSize::Small))
                    .child(input(&self.default, cx)),
            )
    }

    fn form(&self, structure: &Structure, cx: &mut Context<Self>) -> impl IntoElement {
        let change = self.draft.change;
        let selected = self
            .draft
            .columns
            .iter()
            .filter_map(|index| structure.column(*index))
            .collect::<Vec<_>>();
        let field = match change {
            Change::Add => t("Column name"),
            Change::Rename => t("New column name"),
            Change::Index => t("Index name"),
            Change::RenameTable => t("New table name"),
            Change::Drop | Change::Modify | Change::Constraints => "",
        };
        let needs_column = matches!(change, Change::Rename | Change::Drop | Change::Index);
        let mut actions = h_flex().w_full().flex_wrap().gap_1();
        for action in [
            Change::Add,
            Change::Modify,
            Change::Constraints,
            Change::Rename,
            Change::Drop,
            Change::Index,
            Change::RenameTable,
        ] {
            let title = action.label();
            actions = actions.child(
                Button::new(title, title)
                    .toggle_state(change == action)
                    .selected_style(ButtonStyle::Filled)
                    .selected_label_color(Color::Default)
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.start(action, window, cx);
                        if action == Change::Drop {
                            this.focus.focus(window, cx);
                        } else {
                            this.name.focus_handle(cx).focus(window, cx);
                        }
                    })),
            );
        }

        if matches!(change, Change::Modify | Change::Constraints) {
            return v_flex()
                .w_full()
                .gap_2()
                .child(actions)
                .when(self.task.is_none(), |form| {
                    form.child(self.advanced_form(structure, selected, cx))
                });
        }
        v_flex()
            .w_full()
            .gap_2()
            .child(actions)
            .when(needs_column, |form| {
                let text = if selected.is_empty() {
                    t("Select a column").to_owned()
                } else {
                    format!("{}  {}", t("Columns"), selected.join("  →  "))
                };
                form.child(
                    h_flex()
                        .w_full()
                        .flex_wrap()
                        .gap_2()
                        .child(Label::new(text).truncate().color(Color::Accent))
                        .when(change == Change::Index, |row| {
                            row.child(
                                Label::new(t("Select columns in index order"))
                                    .size(LabelSize::Small)
                                    .color(Color::Muted),
                            )
                            .child(
                                Checkbox::new("unique-index", self.draft.unique.into())
                                    .label(t("Unique index"))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.draft.unique = !this.draft.unique;
                                        cx.notify();
                                    })),
                            )
                        })
                        .when(change == Change::Drop, |row| {
                            row.child(
                                Label::new(t("Dropping a column permanently deletes its data."))
                                    .color(Color::Warning),
                            )
                        }),
                )
            })
            .when(change == Change::Add, |form| {
                form.child(self.column_options(cx))
            })
            .child(
                h_flex()
                    .w_full()
                    .flex_wrap()
                    .gap_2()
                    .when(change != Change::Drop, |row| {
                        row.child(Label::new(field).size(LabelSize::Small))
                            .child(input(&self.name, cx))
                    })
                    .child(
                        Button::new("preview-schema", t("Preview SQL"))
                            .style(ButtonStyle::Filled)
                            .color(Color::Default)
                            .disabled(needs_column && selected.is_empty())
                            .on_click(cx.listener(|this, _, window, cx| this.preview(window, cx))),
                    ),
            )
    }

    fn review(&self, preview: &Preview, cx: &mut Context<Self>) -> impl IntoElement {
        let busy = self.task.is_some();
        v_flex()
            .w_full()
            .gap_2()
            .child(
                div()
                    .id("schema-sql")
                    .w_full()
                    .max_h(rems(8.))
                    .overflow_scroll()
                    .px_2()
                    .py_1()
                    .rounded_md()
                    .bg(cx.theme().colors().editor_background)
                    .child(Label::new(preview.sql.clone()).buffer_font(cx)),
            )
            .child(
                h_flex()
                    .w_full()
                    .flex_wrap()
                    .gap_2()
                    .child(Label::new(t("This change may be irreversible.")).color(Color::Warning))
                    .child(div().flex_1())
                    .child(
                        Button::new("edit-schema", t("Edit"))
                            .disabled(busy)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.preview = None;
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("review-schema", t("Review change…"))
                            .style(ButtonStyle::Filled)
                            .color(Color::Default)
                            .disabled(busy)
                            .on_click(cx.listener(|this, _, window, cx| this.submit(window, cx))),
                    ),
            )
    }

    fn navigate(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if !self.focus.is_focused(window)
            || self.task.is_some()
            || self.preview.is_some()
            || event.keystroke.modifiers.modified()
        {
            return;
        }
        let Some(structure) = &self.structure else {
            return;
        };
        let current = self.cursor;
        let mut indices =
            (0..structure.visible.len()).filter(|&index| structure.column(index).is_some());
        let index = match event.keystroke.key.as_str() {
            "space" | "enter" if self.ordered_selection() => {
                if let Some(index) = current {
                    self.select(index, cx);
                }
                cx.stop_propagation();
                return;
            }
            "up" => indices.rfind(|&index| current.is_none_or(|current| index < current)),
            "down" => indices.find(|&index| current.is_none_or(|current| index > current)),
            _ => return,
        };
        if let Some(index) = index {
            if self.ordered_selection() {
                self.move_to(index, cx);
            } else {
                self.select(index, cx);
            }
        }
        cx.stop_propagation();
    }
}

impl EventEmitter<()> for TableDesign {}
impl Focusable for TableDesign {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Item for TableDesign {
    type Event = ();

    fn tab_content_text(&self, _: usize, _: &App) -> SharedString {
        format!("{} · {}", self.table, t("Modify table")).into()
    }

    fn tab_icon(&self, _: &Window, _: &App) -> Option<Icon> {
        Some(Icon::new(IconName::Table))
    }

    fn tab_tooltip_text(&self, _: &App) -> Option<SharedString> {
        Some(connection_target(&self.source).into())
    }

    fn to_item_events(_: &(), emit: &mut dyn FnMut(workspace::item::ItemEvent)) {
        emit(workspace::item::ItemEvent::UpdateTab);
    }

    fn show_toolbar(&self) -> bool {
        false
    }
}

impl Render for TableDesign {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let busy = self.task.is_some();
        let target = connection_target(&self.source);
        let colors = cx.theme().colors();
        v_flex()
            .size_full()
            .overflow_hidden()
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::navigate))
            .bg(colors.editor_background)
            .child(
                h_flex()
                    .w_full()
                    .flex_none()
                    .px_2()
                    .py_1()
                    .gap_2()
                    .border_b_1()
                    .border_color(colors.border)
                    .bg(colors.panel_background)
                    .child(Icon::new(IconName::Table).size(IconSize::Small))
                    .child(Label::new(self.table.clone()).truncate())
                    .child(
                        div()
                            .id("design-source")
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .child(
                                Label::new(target.clone())
                                    .size(LabelSize::Small)
                                    .color(Color::Muted)
                                    .truncate(),
                            )
                            .tooltip(Tooltip::text(target)),
                    )
                    .when(busy, |row| row.child(SpinnerLabel::new()))
                    .child(
                        IconButton::new("refresh-design", IconName::RotateCw)
                            .aria_label(t("Refresh"))
                            .tooltip(Tooltip::text(t("Refresh")))
                            .disabled(busy)
                            .on_click(
                                cx.listener(|this, _, window, cx| this.refresh(None, window, cx)),
                            ),
                    ),
            )
            .when_some(self.structure.as_ref(), |view, structure| {
                view.child(
                    div()
                        .w_full()
                        .flex_1()
                        .min_h_0()
                        .overflow_hidden()
                        .child(self.grid(structure, cx)),
                )
                .child(
                    v_flex()
                        .id("table-design-controls")
                        .w_full()
                        .flex_none()
                        .max_h(relative(0.65))
                        .overflow_y_scroll()
                        .border_t_1()
                        .border_color(cx.theme().colors().border)
                        .bg(cx.theme().colors().panel_background)
                        .p_2()
                        .map(|controls| {
                            if !structure.writable {
                                controls.child(Label::new(t("Read-only")).color(Color::Muted))
                            } else if let Some(preview) = &self.preview {
                                controls.child(self.review(preview, cx))
                            } else {
                                controls.child(self.form(structure, cx))
                            }
                        }),
                )
            })
            .when_some(self.status.clone(), |view, (text, color)| {
                view.child(div().px_2().py_1().child(Label::new(text).color(color)))
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Connection, Saved, add_to_workspace, tests::Audit};
    use database_core::Grant;
    use gpui::{TestAppContext, VisualTestContext};

    fn source(engine: Engine) -> Source {
        Source {
            route: Default::default(),
            id: Uuid::new_v4(),
            name: "Design".into(),
            engine,
            host: "localhost".into(),
            port: engine.port(),
            user: "test".into(),
            database: if engine == Engine::Sqlite {
                std::env::temp_dir()
                    .join("design.sqlite")
                    .to_string_lossy()
                    .into_owned()
            } else {
                "sample".into()
            },
            read_only: false,
            production: false,
            tls: false.into(),
            ca_cert: String::new(),
        }
    }

    fn metadata(engine: Engine) -> Page {
        let mut page = Page::new(&["kind", "name", "definition"]);
        let mut add = |kind: &str, name: &str, detail: &str| {
            assert!(page.push(vec![
                Some(kind.into()),
                Some(name.into()),
                Some(detail.into())
            ]));
        };
        add("column", "id", "INTEGER PRIMARY KEY");
        add("column", "book title", "TEXT");
        add("index", "old", "id");
        match engine {
            Engine::Sqlite => {
                add(
                    "table",
                    "books",
                    "CREATE TABLE books(id INTEGER PRIMARY KEY, title TEXT)",
                );
                add("schema version", "main", "4");
            }
            Engine::Postgres => add("relation", "r", "42:abc"),
            Engine::Mysql | Engine::Mariadb => {
                add("engine", "engine", "InnoDB");
                add(
                    "ddl",
                    "books",
                    "CREATE TABLE books(id INT AUTO_INCREMENT, title TEXT DEFAULT 'x', computed INT GENERATED ALWAYS AS (id + 1))",
                );
            }
            _ => {}
        }
        page
    }

    #[test]
    fn dialects_quote_identifiers_preserve_index_order_and_avoid_rebuilding_columns() -> Result<()>
    {
        for engine in [
            Engine::Sqlite,
            Engine::Mysql,
            Engine::Mariadb,
            Engine::Postgres,
        ] {
            let source = source(engine);
            let structure = Structure::read(&source, "books", metadata(engine))?;
            let quote = if matches!(engine, Engine::Mysql | Engine::Mariadb) {
                '`'
            } else {
                '"'
            };
            let mut draft = Draft {
                change: Change::Add,
                columns: vec![1],
                data_type: "VARCHAR(255)",
                required: true,
                unique: true,
            };
            let sql = |draft: &Draft, name: &str, default: &str| {
                draft
                    .preview(&source, "books", &structure, name, default)
                    .map(|preview| preview.sql)
            };
            assert_eq!(
                sql(&draft, "subtitle", "editor's choice")?,
                format!(
                    "ALTER TABLE {quote}books{quote} ADD COLUMN {quote}subtitle{quote} VARCHAR(255) NOT NULL DEFAULT 'editor''s choice'"
                )
            );
            draft.change = Change::Rename;
            assert_eq!(
                sql(&draft, &format!("book{quote}name"), "")?,
                format!(
                    "ALTER TABLE {quote}books{quote} RENAME COLUMN {quote}book title{quote} TO {quote}book{quote}{quote}name{quote}"
                )
            );
            draft.change = Change::Drop;
            assert_eq!(
                sql(&draft, "", "")?,
                format!("ALTER TABLE {quote}books{quote} DROP COLUMN {quote}book title{quote}")
            );
            draft.change = Change::RenameTable;
            assert_eq!(
                sql(&draft, "all books", "")?,
                format!("ALTER TABLE {quote}books{quote} RENAME TO {quote}all books{quote}")
            );
            draft.change = Change::Index;
            draft.columns.push(0);
            assert_eq!(
                sql(&draft, "by_title", "")?,
                format!(
                    "CREATE UNIQUE INDEX {quote}by_title{quote} ON {quote}books{quote} ({quote}book title{quote}, {quote}id{quote})"
                )
            );
            draft.columns.push(0);
            assert!(sql(&draft, "bad", "").is_err());
            draft.columns = vec![2];
            assert!(sql(&draft, "bad", "").is_err());
        }
        Ok(())
    }

    #[test]
    fn rejects_unverified_views_truncation_protected_targets_and_invalid_input() -> Result<()> {
        let source = source(Engine::Postgres);
        let page = metadata(source.engine);
        let read = |page| Structure::read(&source, "books", page);
        let structure = read(page.clone())?;
        for protected in [
            Source {
                production: true,
                ..source.clone()
            },
            Source {
                read_only: true,
                ..source.clone()
            },
        ] {
            assert!(!Structure::read(&protected, "books", page.clone())?.writable);
            assert!(
                Draft::default()
                    .preview(&protected, "books", &structure, "new", "")
                    .is_err()
            );
        }
        let mut truncated = page.clone();
        truncated.truncated = true;
        assert!(read(truncated).is_err());
        let mut view = page;
        view.rows.pop();
        assert!(!read(view.clone())?.writable);
        view.push(vec![
            Some("view".into()),
            Some("books".into()),
            Some("SELECT 1".into()),
        ]);
        let view = read(view)?;
        assert!(!view.writable);
        assert!(
            Draft::default()
                .preview(&source, "books", &view, "new", "")
                .is_err()
        );
        let mut draft = Draft::default();
        for name in [
            "",
            "id",
            "x; SELECT 1",
            "name\n",
            "a\u{202e}b",
            &"x".repeat(64),
        ] {
            assert!(
                draft
                    .preview(&source, "books", &structure, name, "")
                    .is_err()
            );
        }
        draft.data_type = "INTEGER";
        assert!(
            draft
                .preview(&source, "books", &structure, "created", "0, DROP COLUMN id")
                .is_err()
        );
        draft.data_type = "INTEGER, DROP COLUMN id";
        assert!(
            draft
                .preview(&source, "books", &structure, "created", "")
                .is_err()
        );
        Ok(())
    }

    fn wait_for_review(cx: &mut VisualTestContext, sql: &str) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !cx.has_pending_prompt() && std::time::Instant::now() < deadline {
            cx.run_until_parked();
            std::thread::yield_now();
        }
        assert!(
            cx.pending_prompt()
                .is_some_and(|(_, text)| text.contains(sql) && text.contains("Schema change"))
        );
    }

    fn answer(cx: &mut VisualTestContext, sql: &str, button: &str) {
        wait_for_review(cx, sql);
        cx.simulate_prompt_answer(button);
    }

    async fn finish(view: &Entity<TableDesign>, cx: &mut VisualTestContext) {
        while let Some(task) = view.update(cx, |view, _| view.task.take()) {
            task.await;
        }
        cx.run_until_parked();
    }

    #[gpui::test]
    async fn sqlite_schema_change_requires_fresh_structure_and_one_approval(
        cx: &mut TestAppContext,
    ) {
        let directory = tempfile::tempdir().expect("fixture");
        let file = directory.path().join("books.sqlite");
        std::fs::File::create_new(&file).expect("SQLite file");
        let source = Source {
            database: file.to_string_lossy().into_owned(),
            ..source(Engine::Sqlite)
        };
        cx.executor().allow_parking();
        cx.update(|cx| {
            let settings = settings::SettingsStore::test(cx);
            cx.set_global(settings);
            cx.set_global(db::AppDatabase::test_new());
            cx.set_global(Audit(directory.path().join("audit")));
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
        panel.update(cx, |panel, _| {
            panel.sources.push(Saved {
                source: source.clone(),
                credential: false,
                group: String::new(),
            });
            panel.connections.insert(
                source.id,
                Connection {
                    columns: Default::default(),
                    revision: Uuid::new_v4(),
                    session: Session::new(source.clone(), Grant::None),
                    page: Page::default(),
                    filter: String::new(),
                },
            );
        });
        let external_change = |sql: &str, cx: &mut VisualTestContext| {
            let task = cx.update(|window, cx| {
                DatabasePanel::run(
                    panel.clone(),
                    source.clone(),
                    Operation::Query(sql.into()),
                    window,
                    cx,
                )
            });
            answer(cx, sql, "Apply once");
            task
        };
        external_change(
            "CREATE TABLE books(id INTEGER PRIMARY KEY, title TEXT DEFAULT 'x')",
            cx,
        )
        .await
        .expect("fixture");
        cx.update(|window, cx| {
            open(
                panel.clone(),
                source.clone(),
                "books".into(),
                Some("title".into()),
                window,
                cx,
            )
        });
        let view = workspace
            .read_with(cx, |workspace, cx| {
                workspace.active_item_as::<TableDesign>(cx)
            })
            .expect("design item");
        finish(&view, cx).await;
        let preview = |name: &str, cx: &mut VisualTestContext| {
            view.update_in(cx, |this, window, cx| {
                this.name.update(cx, |editor, cx| {
                    editor.set_text(name.to_owned(), window, cx)
                });
                this.preview(window, cx);
                this.preview.as_ref().expect("preview").sql.clone()
            })
        };
        let submit = |cx: &mut VisualTestContext| {
            view.update_in(cx, |this, window, cx| this.submit(window, cx))
        };
        let rename = preview("subtitle", cx);
        assert_eq!(
            rename,
            r#"ALTER TABLE "books" RENAME COLUMN "title" TO "subtitle""#
        );
        assert!(!cx.has_pending_prompt());
        submit(cx);
        answer(cx, &rename, "Cancel");
        finish(&view, cx).await;
        assert_eq!(preview("subtitle", cx), rename);
        submit(cx);
        answer(cx, &rename, "Apply once");
        finish(&view, cx).await;
        view.read_with(cx, |this, _| {
            let structure = this.structure.as_ref().expect("refreshed structure");
            assert_eq!(structure.column(1), Some("subtitle"));
            assert!(
                structure
                    .page
                    .rows
                    .iter()
                    .flatten()
                    .flatten()
                    .any(|text| text.contains("DEFAULT 'x'"))
            );
        });
        view.update_in(cx, |this, window, cx| {
            this.start(Change::Modify, window, cx)
        });
        let rebuild = preview("VARCHAR(64)", cx);
        assert!(rebuild.contains("VARCHAR(64)") && rebuild.contains("foreign_key_check"));
        submit(cx);
        answer(cx, &rebuild, "Cancel");
        finish(&view, cx).await;
        assert_eq!(preview("VARCHAR(64)", cx), rebuild);
        submit(cx);
        answer(cx, &rebuild, "Apply once");
        finish(&view, cx).await;
        view.update_in(cx, |this, window, cx| {
            let metadata = this.structure.as_ref().expect("updated type");
            assert!(
                metadata
                    .entry(1)
                    .is_some_and(|(_, _, detail)| detail == "VARCHAR(64)")
            );
            this.start(Change::Constraints, window, cx);
            this.select(0, cx);
        });
        let add = preview("unique_pair", cx);
        assert!(add.contains("unique_pair") && add.contains("UNIQUE"));
        submit(cx);
        answer(cx, &add, "Apply once");
        finish(&view, cx).await;
        view.update_in(cx, |this, window, cx| {
            let metadata = this.structure.as_ref().expect("updated constraints");
            let choice = (ConstraintKind::Unique, "unique_pair".to_owned());
            assert!(
                metadata
                    .page
                    .table_constraints(Engine::Sqlite)
                    .contains(&choice)
            );
            this.start(Change::Constraints, window, cx);
            this.mode = Mode::Drop;
            this.drop_constraint = Some(choice);
        });
        let drop = preview("", cx);
        assert!(!drop.contains("unique_pair"));
        submit(cx);
        answer(cx, &drop, "Apply once");
        finish(&view, cx).await;
        for (action, name, sql) in [
            (
                Change::Add,
                "new column",
                r#"ALTER TABLE "books" ADD COLUMN "new column" TEXT"#,
            ),
            (
                Change::Drop,
                "",
                r#"ALTER TABLE "books" DROP COLUMN "new column""#,
            ),
            (
                Change::Index,
                "by_title",
                r#"CREATE INDEX "by_title" ON "books" ("subtitle", "id")"#,
            ),
            (
                Change::RenameTable,
                "library",
                r#"ALTER TABLE "books" RENAME TO "library""#,
            ),
        ] {
            view.update_in(cx, |this, window, cx| {
                this.start(action, window, cx);
                if action == Change::Index {
                    this.select(1, cx);
                    this.select(0, cx);
                }
            });
            assert_eq!(preview(name, cx), sql);
            assert!(!cx.has_pending_prompt());
            submit(cx);
            answer(cx, sql, "Apply once");
            finish(&view, cx).await;
            view.read_with(cx, |this, _| {
                assert!(matches!(this.status, Some((_, Color::Success))));
            });
        }
        view.read_with(cx, |this, _| {
            assert_eq!(this.table, "library");
            let structure = this.structure.as_ref().expect("renamed table");
            assert!(
                (0..structure.visible.len())
                    .any(|index| matches!(structure.entry(index), Some(("index", "by_title", _))))
            );
        });
        preview("author", cx);
        external_change("ALTER TABLE library ADD COLUMN price INTEGER", cx)
            .await
            .expect("external change");
        submit(cx);
        finish(&view, cx).await;
        assert!(!cx.has_pending_prompt());
        view.update_in(cx, |this, window, cx| {
            assert!(
                this.status
                    .as_ref()
                    .is_some_and(|(text, _)| text.contains("structure changed"))
            );
            this.refresh(None, window, cx);
        });
        finish(&view, cx).await;
        let statement = preview("author", cx);
        submit(cx);
        wait_for_review(cx, &statement);
        let audit = directory.path().join("concurrent-audit");
        let independent = Session::new(source.clone(), Grant::None);
        cx.update(|_, cx| {
            gpui_tokio::Tokio::spawn_result(cx, async move {
                for statement in [
                    "ALTER TABLE library RENAME TO original",
                    "CREATE TABLE library(id INTEGER PRIMARY KEY, replacement TEXT)",
                ] {
                    database_core::Request::prepare(
                        independent.clone(),
                        Actor::User,
                        Operation::Query(statement.into()),
                        audit.clone(),
                    )
                    .await?
                    .execute(zeroize::Zeroizing::new(String::new()), true)
                    .await?;
                }
                anyhow::Ok(())
            })
        })
        .await
        .expect("replace the table while the approval dialog is open");
        cx.simulate_prompt_answer("Apply once");
        finish(&view, cx).await;
        view.update_in(cx, |this, window, cx| {
            assert!(
                this.status
                    .as_ref()
                    .is_some_and(|(text, _)| text.contains("structure changed")),
                "Approval for the original table must not apply to its replacement"
            );
            this.refresh(None, window, cx);
        });
        finish(&view, cx).await;
        view.read_with(cx, |this, _| {
            let structure = this.structure.as_ref().expect("replacement");
            assert_eq!(structure.column(1), Some("replacement"));
            assert!(structure.column(2).is_none());
        });
        preview("author", cx);
        panel.update(cx, |panel, _| {
            let connection = panel.connections.get_mut(&source.id).expect("connection");
            connection.session.close();
            connection.session = Session::new(source.clone(), Grant::None);
        });
        submit(cx);
        finish(&view, cx).await;
        assert!(!cx.has_pending_prompt());
        assert!(view.read_with(cx, |this, _| this.preview.is_none()
            && matches!(this.status, Some((_, Color::Error)))));
    }
}

#[cfg(all(test, target_os = "macos"))]
pub(super) fn visual_form(
    workspace: &Entity<workspace::Workspace>,
    foreign: bool,
    window: &mut Window,
    cx: &mut App,
) -> bool {
    let Some(view) = workspace.read(cx).active_item_as::<TableDesign>(cx) else {
        return false;
    };
    view.update(cx, |this, cx| {
        let Some(structure) = this
            .structure
            .as_ref()
            .filter(|structure| structure.writable)
        else {
            return false;
        };
        let column = if foreign { "customer_id" } else { "total" };
        let Some(index) =
            (0..structure.visible.len()).find(|&index| structure.column(index) == Some(column))
        else {
            return false;
        };
        if this.task.is_some() || this.preview.is_some() {
            return false;
        }
        this.start(Change::Modify, window, cx);
        this.select(index, cx);
        if foreign {
            this.start(Change::Constraints, window, cx);
            this.mode = Mode::Foreign;
            this.on_update = ReferenceAction::Cascade;
            this.on_delete = ReferenceAction::Restrict;
            this.target_table
                .update(cx, |editor, cx| editor.set_text("customers", window, cx));
            this.target_columns
                .update(cx, |editor, cx| editor.set_text("id", window, cx));
        }
        this.name.update(cx, |editor, cx| {
            editor.set_text(
                if foreign {
                    "fk_orders_customer"
                } else {
                    "DECIMAL(14,2)"
                },
                window,
                cx,
            )
        });
        cx.notify();
        true
    })
}
