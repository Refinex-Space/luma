use super::{Action, AdminDialog};
use crate::connection::input;
use anyhow::Result;
use database_core::{
    Source,
    admin::{COLUMN_TYPES, Column, Draft, Inspection, Plan},
};
use editor::{Editor, EditorEvent};
use gpui::{Entity, Focusable, Subscription};
use std::sync::Arc;
use ui::{Checkbox, ContextMenu, PopoverMenu, Tooltip, prelude::*, t};
use util::ResultExt as _;

struct Field {
    editor: Entity<Editor>,
    _edits: Subscription,
}

impl Field {
    fn new(
        text: &str,
        placeholder: &str,
        window: &mut Window,
        cx: &mut Context<AdminDialog>,
    ) -> Self {
        let editor = cx.new(|cx| {
            let mut editor = Editor::single_line(window, cx);
            editor.set_show_edit_predictions(Some(false), window, cx);
            editor.set_placeholder_text(placeholder, window, cx);
            if !text.is_empty() {
                editor.set_text(text.to_owned(), window, cx);
            }
            editor
        });
        let edits = cx.subscribe(&editor, |_, _, event, cx| {
            if matches!(event, EditorEvent::Edited { .. }) {
                cx.notify();
            }
        });
        Self {
            editor,
            _edits: edits,
        }
    }

    fn value(&self, cx: &App) -> String {
        self.editor.read(cx).text(cx)
    }
}

struct ColumnRow {
    name: Field,
    data_type: String,
    parameters: Vec<(&'static str, Field)>,
    primary: bool,
    required: bool,
    auto: bool,
}

impl ColumnRow {
    fn new(key: bool, window: &mut Window, cx: &mut Context<AdminDialog>) -> Self {
        let mut column = Self {
            name: Field::new(if key { "id" } else { "" }, t("Column name"), window, cx),
            data_type: String::new(),
            parameters: Vec::new(),
            primary: key,
            required: key,
            auto: key,
        };
        column.set_type(if key { "BIGINT" } else { "VARCHAR" }, window, cx);
        column
    }

    fn set_type(&mut self, kind: &str, window: &mut Window, cx: &mut Context<AdminDialog>) {
        if self.data_type == kind {
            return;
        }
        self.data_type = kind.to_owned();
        let defaults: &[(&str, &str)] = match kind {
            "VARCHAR" => &[(t("Length"), "255")],
            "CHAR" => &[(t("Length"), "36")],
            "DECIMAL" => &[(t("Precision"), "12"), (t("Decimal places"), "2")],
            _ => &[],
        };
        self.parameters = defaults
            .iter()
            .map(|&(label, value)| (label, Field::new(value, label, window, cx)))
            .collect();
        if !matches!(kind, "BIGINT" | "INT" | "SMALLINT" | "TINYINT") {
            self.auto = false;
        }
    }

    fn data_type(&self, cx: &App) -> String {
        if self.parameters.is_empty() {
            return self.data_type.clone();
        }
        let values = self
            .parameters
            .iter()
            .map(|(_, field)| field.value(cx))
            .collect::<Vec<_>>();
        format!("{}({})", self.data_type, values.join(","))
    }
}

pub(super) struct Form {
    pub(super) inspection: Arc<Inspection>,
    name: Option<Field>,
    columns: Vec<ColumnRow>,
    charset: String,
    collation: String,
    confirm: Option<Field>,
}

#[derive(Clone, Copy)]
enum Choice {
    Charset,
    Collation,
    Type(usize),
}

impl Form {
    pub(super) fn new(
        action: &Action,
        inspection: Arc<Inspection>,
        window: &mut Window,
        cx: &mut Context<AdminDialog>,
    ) -> Self {
        let (charset, collation) = inspection.defaults();
        let name = match action {
            Action::CreateDatabase => Some(Field::new("", t("Database name"), window, cx)),
            Action::CreateTable => Some(Field::new("", t("Table name"), window, cx)),
            Action::RenameTable(table) => {
                Some(Field::new(table, t("Target table name"), window, cx))
            }
            Action::CopyTable(table, _) => Some(Field::new(
                &format!("{table}_copy"),
                t("Target table name"),
                window,
                cx,
            )),
            _ => None,
        };
        let confirm = matches!(
            action,
            Action::DropDatabase | Action::DropTable(_) | Action::TruncateTable(_)
        )
        .then(|| Field::new("", t("Enter the exact target"), window, cx));
        let columns = if *action == Action::CreateTable {
            vec![ColumnRow::new(true, window, cx)]
        } else {
            Vec::new()
        };
        Self {
            name,
            columns,
            confirm,
            charset: charset.into(),
            collation: collation.into(),
            inspection,
        }
    }

    pub(super) fn editors(&self) -> impl Iterator<Item = &Entity<Editor>> {
        self.name
            .iter()
            .chain(self.columns.iter().flat_map(|column| {
                std::iter::once(&column.name)
                    .chain(column.parameters.iter().map(|(_, field)| field))
            }))
            .chain(self.confirm.iter())
            .map(|field| &field.editor)
    }

    pub(super) fn confirmation(&self, cx: &App) -> String {
        self.confirm
            .as_ref()
            .map(|field| field.value(cx))
            .unwrap_or_default()
    }

    pub(super) fn confirmed(&self, action: &Action, source: &Source, cx: &App) -> bool {
        action
            .confirmation(source)
            .is_none_or(|target| target == self.confirmation(cx))
    }

    pub(super) fn plan(&self, cx: &App) -> Result<Plan> {
        self.inspection.plan(Draft {
            name: self
                .name
                .as_ref()
                .map(|field| field.value(cx))
                .unwrap_or_default(),
            charset: self.charset.clone(),
            collation: self.collation.clone(),
            columns: self
                .columns
                .iter()
                .map(|column| Column {
                    name: column.name.value(cx),
                    data_type: column.data_type(cx),
                    primary: column.primary,
                    required: column.required,
                    auto_increment: column.auto,
                })
                .collect(),
        })
    }

    fn select(
        &mut self,
        choice: Choice,
        value: &str,
        window: &mut Window,
        cx: &mut Context<AdminDialog>,
    ) {
        match choice {
            Choice::Charset => {
                if self.charset != value
                    && let Some((charset, collation)) = self
                        .inspection
                        .collations()
                        .iter()
                        .find(|(name, _)| name == value)
                {
                    self.charset.clone_from(charset);
                    self.collation.clone_from(collation);
                }
            }
            Choice::Collation => self.collation = value.to_owned(),
            Choice::Type(index) => {
                if let Some(column) = self.columns.get_mut(index) {
                    column.set_type(value, window, cx);
                }
            }
        }
    }

    fn menu(&self, choice: Choice, busy: bool, cx: &mut Context<AdminDialog>) -> impl IntoElement {
        let (id, current, mut options) = match choice {
            Choice::Charset => (
                0,
                self.charset.clone(),
                self.inspection
                    .collations()
                    .iter()
                    .map(|(charset, _)| charset.clone())
                    .collect::<Vec<_>>(),
            ),
            Choice::Collation => (
                1,
                self.collation.clone(),
                self.inspection
                    .collations()
                    .iter()
                    .filter(|(charset, _)| charset == &self.charset)
                    .map(|(_, collation)| collation.clone())
                    .collect(),
            ),
            Choice::Type(index) => (
                index + 2,
                self.columns
                    .get(index)
                    .map(|col| col.data_type.clone())
                    .unwrap_or_default(),
                COLUMN_TYPES.iter().map(|name| name.to_string()).collect(),
            ),
        };
        options.dedup();
        let dialog = cx.weak_entity();
        PopoverMenu::new(("admin-menu", id))
            .trigger(
                Button::new(("admin-option", id), current.clone())
                    .style(ButtonStyle::Outlined)
                    .disabled(busy)
                    .end_icon(Icon::new(IconName::ChevronDown).size(IconSize::Small)),
            )
            .menu(move |window, cx| {
                Some(ContextMenu::build(window, cx, |mut menu, _, _| {
                    for value in &options {
                        let dialog = dialog.clone();
                        let value = value.clone();
                        menu = menu.toggleable_entry(
                            value.clone(),
                            value == current,
                            IconPosition::Start,
                            None,
                            move |window, cx| {
                                dialog
                                    .update(cx, |dialog, cx| {
                                        if let Some(form) = &mut dialog.form {
                                            form.select(choice, &value, window, cx);
                                            cx.notify();
                                        }
                                    })
                                    .log_err();
                            },
                        );
                    }
                    menu
                }))
            })
    }

    pub(super) fn render_confirmation(&self, target: String, cx: &App) -> impl IntoElement {
        v_flex()
            .id("admin-confirm-target")
            .gap_1()
            .flex_none()
            .child(Label::new(format!("{}  {target}", t("Type to confirm"))))
            .when_some(self.confirm.as_ref(), |body, confirm| {
                body.child(h_flex().child(input(&confirm.editor, cx)))
            })
    }

    pub(super) fn render_fields(
        &self,
        action: &Action,
        busy: bool,
        cx: &mut Context<AdminDialog>,
    ) -> impl IntoElement {
        let mut fields = v_flex().flex_none().gap_2();
        if let Some(name) = &self.name {
            let label = match action {
                Action::CreateDatabase => t("Database name"),
                Action::CreateTable => t("Table name"),
                _ => t("Target table name"),
            };
            fields = fields.child(
                h_flex()
                    .id("admin-name")
                    .gap_2()
                    .child(Label::new(label).size(LabelSize::Small))
                    .child(input(&name.editor, cx)),
            );
        }
        if matches!(action, Action::CreateDatabase | Action::EditDatabase) {
            fields = fields.child(
                h_flex()
                    .gap_3()
                    .flex_wrap()
                    .child(Label::new(t("Character set")).size(LabelSize::Small))
                    .child(self.menu(Choice::Charset, busy, cx))
                    .child(Label::new(t("Collation")).size(LabelSize::Small))
                    .child(self.menu(Choice::Collation, busy, cx)),
            );
        }
        if *action == Action::CreateTable {
            fields = fields.child(
                h_flex()
                    .gap_2()
                    .justify_between()
                    .child(
                        Label::new(t("Columns"))
                            .color(Color::Muted)
                            .size(LabelSize::Small),
                    )
                    .child(
                        Button::new("admin-add-column", t("Add column"))
                            .start_icon(Icon::new(IconName::Plus).size(IconSize::Small))
                            .disabled(busy || self.columns.len() >= 128)
                            .on_click(cx.listener(|this, _, window, cx| {
                                if let Some(form) = &mut this.form {
                                    let row = ColumnRow::new(false, window, cx);
                                    row.name.editor.focus_handle(cx).focus(window, cx);
                                    form.columns.push(row);
                                    cx.notify();
                                }
                            })),
                    ),
            );
            let mut rows = v_flex()
                .id("admin-columns")
                .max_h(rems(13.))
                .overflow_scroll()
                .gap_2();
            for (index, column) in self.columns.iter().enumerate() {
                rows = rows.child(
                    h_flex()
                        .gap_2()
                        .min_w(px(585.))
                        .flex_none()
                        .child(input(&column.name.editor, cx))
                        .child(self.menu(Choice::Type(index), busy, cx))
                        .children(column.parameters.iter().map(|(label, field)| {
                            let width = if column.data_type == "VARCHAR" {
                                72.
                            } else {
                                52.
                            };
                            h_flex()
                                .gap_1()
                                .flex_none()
                                .child(
                                    Label::new(*label)
                                        .size(LabelSize::Small)
                                        .color(Color::Muted),
                                )
                                .child(h_flex().w(px(width)).child(input(&field.editor, cx)))
                        }))
                        .child(
                            Checkbox::new(("admin-primary", index), column.primary.into())
                                .label(t("Primary key"))
                                .label_size(LabelSize::Small)
                                .disabled(busy)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if let Some(row) = this
                                        .form
                                        .as_mut()
                                        .and_then(|form| form.columns.get_mut(index))
                                    {
                                        row.primary = !row.primary;
                                        row.required |= row.primary;
                                        row.auto &= row.primary;
                                        cx.notify();
                                    }
                                })),
                        )
                        .child(
                            Checkbox::new(("admin-required", index), column.required.into())
                                .label(t("Not null"))
                                .label_size(LabelSize::Small)
                                .disabled(busy || column.primary)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if let Some(row) = this
                                        .form
                                        .as_mut()
                                        .and_then(|form| form.columns.get_mut(index))
                                    {
                                        row.required = !row.required;
                                        cx.notify();
                                    }
                                })),
                        )
                        .child(
                            Checkbox::new(("admin-auto", index), column.auto.into())
                                .label(t("Auto increment"))
                                .label_size(LabelSize::Small)
                                .disabled(
                                    busy || !column.primary
                                        || !matches!(
                                            column.data_type.as_str(),
                                            "BIGINT" | "INT" | "SMALLINT" | "TINYINT"
                                        ),
                                )
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if let Some(row) = this
                                        .form
                                        .as_mut()
                                        .and_then(|form| form.columns.get_mut(index))
                                    {
                                        row.auto = !row.auto;
                                        cx.notify();
                                    }
                                })),
                        )
                        .child(
                            IconButton::new(("admin-remove", index), IconName::Trash)
                                .tooltip(Tooltip::text(t("Remove column")))
                                .disabled(busy || self.columns.len() <= 1)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if let Some(form) = &mut this.form
                                        && form.columns.len() > 1
                                        && index < form.columns.len()
                                    {
                                        form.columns.remove(index);
                                        cx.notify();
                                    }
                                })),
                        ),
                );
            }
            fields = fields.child(rows);
        }
        fields
    }
}

#[cfg(all(test, target_os = "macos"))]
impl Form {
    pub(super) fn preview_columns(&mut self, window: &mut Window, cx: &mut Context<AdminDialog>) {
        for (name, kind) in [("product", "VARCHAR"), ("price", "DECIMAL")] {
            let mut row = ColumnRow::new(false, window, cx);
            row.name
                .editor
                .update(cx, |editor, cx| editor.set_text(name, window, cx));
            row.set_type(kind, window, cx);
            self.columns.push(row);
        }
    }

    pub(super) fn preview_collation(&mut self) -> Result<()> {
        let pair = self
            .inspection
            .collations()
            .iter()
            .find(|(charset, collation)| charset == &self.charset && collation != &self.collation)
            .ok_or_else(|| anyhow::anyhow!("No other collation"))?;
        self.collation.clone_from(&pair.1);
        Ok(())
    }
}
