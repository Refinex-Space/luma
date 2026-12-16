mod form;
#[cfg(test)]
mod tests;

use super::{DatabasePanel, connection, connection_target, read_secret};
use anyhow::Result;
pub(super) use database_core::admin::Action;
use database_core::{
    Actor, Session, Source,
    admin::{self, Inspection},
};
use form::Form;
use gpui::{
    DismissEvent, Entity, EventEmitter, FocusHandle, Focusable, KeyDownEvent, PromptLevel,
    Subscription, Task,
};
use gpui_tokio::Tokio;
use ui::{SpinnerLabel, prelude::*, t};
use util::ResultExt as _;
use workspace::{DismissDecision, ModalView};

pub(super) fn open(
    panel: Entity<DatabasePanel>,
    mut source: Source,
    action: Action,
    window: &mut Window,
    cx: &mut App,
) {
    let workspace = panel.read(cx).workspace.clone();
    if action == Action::CreateDatabase {
        source.database.clear();
    }
    let Ok((session, credential)) = panel.read(cx).admin_session(&source) else {
        panel.update(cx, |panel, cx| {
            panel.error(t("Data source changed or disconnected"));
            cx.notify();
        });
        return;
    };
    window.defer(cx, move |window, cx| {
        workspace
            .update(cx, |workspace, cx| {
                if !workspace.project().read(cx).is_local() || !session.active() {
                    return;
                }
                workspace.toggle_modal(window, cx, |window, cx| {
                    let mut dialog = AdminDialog {
                        session,
                        credential,
                        action,
                        focus: cx.focus_handle(),
                        task: None,
                        form: None,
                        error: None,
                        _connection: cx.observe(&panel, |this: &mut AdminDialog, _, cx| {
                            if !this.session.active() {
                                cx.emit(DismissEvent);
                            }
                        }),
                        panel,
                    };
                    dialog.inspect(window, cx);
                    dialog
                });
            })
            .log_err();
    });
}

pub(super) struct AdminDialog {
    panel: Entity<DatabasePanel>,
    session: Session,
    credential: bool,
    action: Action,
    focus: FocusHandle,
    form: Option<Form>,
    error: Option<String>,
    task: Option<Task<()>>,
    _connection: Subscription,
}

fn label(action: &Action) -> &'static str {
    match action {
        Action::CreateDatabase => t("New database"),
        Action::EditDatabase => t("Edit database"),
        Action::DropDatabase => t("Drop database"),
        Action::CreateTable => t("New table"),
        Action::DropTable(_) => t("Drop table"),
        Action::TruncateTable(_) => t("Truncate table"),
        Action::RenameTable(_) => t("Rename table"),
        Action::CopyTable(_, false) => t("Copy table structure"),
        Action::CopyTable(_, true) => t("Copy table structure and data"),
    }
}

fn impact(action: &Action, inspection: &Inspection) -> String {
    let affected = || {
        let triggers = inspection.triggers();
        format!(
            "{} ({})  {}",
            t("Trigger"),
            triggers.len(),
            triggers.join(", ")
        )
    };
    match action {
        Action::CreateDatabase => t("Creates an empty database with the selected defaults.").into(),
        Action::EditDatabase => {
            let (charset, collation) = inspection.defaults();
            format!("{} · {charset} / {collation}\n{}", t("Current defaults"), t("Existing tables and stored routines keep their character sets."))
        }
        Action::DropDatabase => format!("{} · {}\n{}", t("Visible objects"), inspection.visible_objects(), t("Permanently deletes the database and all objects, including hidden objects.")),
        Action::CreateTable => t("Creates an empty InnoDB table in this database.").into(),
        Action::DropTable(_) => format!("{}\n{}", t("Permanently deletes this table, its data and triggers."), affected()),
        Action::TruncateTable(_) => t("Permanently removes every row and resets auto increment.").into(),
        Action::RenameTable(_) => format!("{}\n{}", t("Triggers stay attached. References in views, routines and queries may need updating."), affected()),
        Action::CopyTable(_, false) => t("Creates an empty table. Foreign keys and triggers are excluded.").into(),
        Action::CopyTable(_, true) => t("Copies all rows without foreign keys or triggers. If copying fails the new table may remain.").into(),
    }
}

impl AdminDialog {
    pub(super) fn ready(&self) -> bool {
        self.form.is_some() && self.task.is_none() && self.session.active()
    }

    fn inspect(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.task.is_some() {
            return;
        }
        let session = self.session.clone();
        let secret = read_secret(&session, self.credential, cx);
        let action = self.action.clone();
        #[cfg(test)]
        let audit = cx.global::<super::tests::Audit>().0.clone();
        #[cfg(not(test))]
        let audit = paths::database_dir().join("database-audit.log");
        self.error = None;
        self.task = Some(cx.spawn_in(window, async move |this, cx| {
            let result = async {
                let secret = secret.await?;
                cx.update(|_, cx| {
                    Tokio::spawn_result(
                        cx,
                        admin::inspect(session, Actor::User, action, audit, secret),
                    )
                })?
                .await
            }
            .await;
            this.update_in(cx, |this, window, cx| {
                this.task = None;
                if !this.session.active() {
                    cx.emit(DismissEvent);
                    return;
                }
                match result {
                    Ok(inspection) => {
                        let form = Form::new(&this.action, inspection, window, cx);
                        if let Some(editor) = form.editors().next() {
                            editor.focus_handle(cx).focus(window, cx);
                        }
                        this.form = Some(form);
                    }
                    Err(error) => this.error = Some(t(&error.to_string()).to_owned()),
                }
                cx.notify();
            })
            .log_err();
        }));
        cx.notify();
    }

    fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(form) = &self.form else { return };
        if !self.ready() || !form.confirmed(&self.action, self.session.source(), cx) {
            return;
        }
        let Ok(plan) = form.plan(cx) else { return };
        let confirmation = form.confirmation(cx);
        let message = format!(
            "{}\n{}\n\n{}\n\n{}",
            label(&self.action),
            connection_target(self.session.source()),
            impact(&self.action, &form.inspection),
            plan.preview()
        );
        let response = window.prompt(
            PromptLevel::Critical,
            t("Review database change"),
            Some(&message),
            &[t("Cancel"), t("Apply once")],
            cx,
        );
        self.error = None;
        let session = self.session.clone();
        let credential = self.credential;
        for field in form.editors() {
            field.update(cx, |editor, _| editor.set_read_only(true));
        }
        self.task = Some(cx.spawn_in(window, async move |this, cx| {
            let approved = response.await == Ok(1);
            let result: Result<()> = async {
                let secret = if approved {
                    cx.update(|_, cx| read_secret(&session, credential, cx))?
                        .await?
                } else {
                    zeroize::Zeroizing::new(String::new())
                };
                cx.update(|_, cx| {
                    Tokio::spawn_result(cx, plan.execute(secret, confirmation, approved))
                })?
                .await
            }
            .await;
            this.update_in(cx, |this, window, cx| {
                this.task = None;
                if !this.session.active() {
                    cx.emit(DismissEvent);
                    return;
                }
                let dropped = this.action.database_may_be_dropped(&result);
                match result {
                    Ok(()) => {
                        this.panel.update(cx, |panel, cx| {
                            panel.admin_changed(this.session.source(), dropped, window, cx);
                        });
                        cx.emit(DismissEvent);
                    }
                    Err(error) => {
                        let message = error.to_string();
                        if message != "Change not approved" {
                            this.error = Some(t(&message).to_owned());
                            if approved {
                                this.panel.update(cx, |panel, cx| {
                                    panel.admin_changed(this.session.source(), dropped, window, cx);
                                });
                                this.form = None;
                            }
                        }
                        if let Some(form) = &this.form {
                            for field in form.editors() {
                                field.update(cx, |editor, _| editor.set_read_only(false));
                            }
                        }
                    }
                }
                cx.notify();
            })
            .log_err();
        }));
        cx.notify();
    }

    fn key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let key = &event.keystroke;
        if key.key == "escape" && !key.modifiers.modified() {
            if !self.applying() {
                cx.emit(DismissEvent);
            }
        } else if key.key == "tab"
            && key.modifiers.number_of_modifiers() == u8::from(key.modifiers.shift)
        {
            let Some(form) = &self.form else { return };
            let mut handles: Vec<_> = form
                .editors()
                .map(|editor| editor.focus_handle(cx))
                .collect();
            if key.modifiers.shift {
                handles.reverse();
            }
            let index = handles
                .iter()
                .position(|handle| handle.is_focused(window))
                .map_or(0, |index| index + 1);
            if let Some(handle) = handles.get(index).or_else(|| handles.first()) {
                handle.focus(window, cx);
            }
        } else {
            return;
        }
        cx.stop_propagation();
    }

    fn applying(&self) -> bool {
        self.task.is_some() && self.form.is_some()
    }
}

impl EventEmitter<DismissEvent> for AdminDialog {}

impl ModalView for AdminDialog {
    fn on_before_dismiss(&mut self, _: &mut Window, _: &mut Context<Self>) -> DismissDecision {
        DismissDecision::Dismiss(!self.applying() || !self.session.active())
    }

    fn fade_out_background(&self) -> bool {
        true
    }
}

impl Focusable for AdminDialog {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Render for AdminDialog {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let source = self.session.source();
        let destructive = self.action.confirmation(source).is_some();
        let title = if let Some(table) = self.action.table() {
            format!("{} · {table}", label(&self.action))
        } else {
            label(&self.action).to_owned()
        };
        let mut body = v_flex()
            .id("admin-scroll")
            .max_h((window.viewport_size().height - px(280.)).clamp(px(120.), px(570.)))
            .overflow_y_scroll()
            .gap_2();
        let mut enabled = false;
        if let Some(form) = &self.form {
            let plan = form.plan(cx);
            enabled = self.ready() && plan.is_ok() && form.confirmed(&self.action, source, cx);
            body = body
                .child(form.render_fields(&self.action, self.applying(), cx))
                .child(
                    Label::new(t("SQL preview"))
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                )
                .child(
                    div()
                        .id("admin-preview")
                        .w_full()
                        .flex_none()
                        .max_h(rems(9.))
                        .overflow_scroll()
                        .px_2()
                        .py_1()
                        .rounded_md()
                        .bg(cx.theme().colors().editor_background)
                        .child(match plan {
                            Ok(plan) => Label::new(plan.preview()).buffer_font(cx),
                            Err(error) => {
                                Label::new(t(&error.to_string()).to_owned()).color(Color::Muted)
                            }
                        }),
                )
                .child(
                    Label::new(impact(&self.action, &form.inspection))
                        .size(LabelSize::Small)
                        .color(if destructive {
                            Color::Error
                        } else {
                            Color::Muted
                        }),
                )
                .when_some(self.action.confirmation(source), |body, target| {
                    body.child(form.render_confirmation(target, cx))
                });
        }
        if let Some(error) = &self.error {
            body = body.child(Label::new(error.clone()).color(Color::Error));
        }
        if self.task.is_some() {
            body = body.child(
                h_flex()
                    .gap_2()
                    .child(SpinnerLabel::new())
                    .child(Label::new(if self.applying() {
                        t("Applying change…")
                    } else {
                        t("Loading metadata…")
                    })),
            );
        }
        let width = if self.action == Action::CreateTable {
            710.
        } else {
            560.
        };
        v_flex()
            .id("database-admin")
            .elevation_2(cx)
            .track_focus(&self.focus)
            .capture_key_down(cx.listener(Self::key))
            .w((window.viewport_size().width - px(52.)).clamp(px(290.), px(width)))
            .gap_3()
            .p_4()
            .child(
                v_flex()
                    .gap_1()
                    .child(
                        h_flex()
                            .gap_2()
                            .child(connection::engine_icon(source.engine, cx))
                            .child(
                                Label::new(title)
                                    .weight(gpui::FontWeight::MEDIUM)
                                    .truncate(),
                            ),
                    )
                    .child(
                        Label::new(connection_target(source))
                            .color(Color::Muted)
                            .size(LabelSize::Small),
                    ),
            )
            .child(body)
            .child(
                h_flex()
                    .gap_2()
                    .border_t_1()
                    .border_color(cx.theme().colors().border)
                    .pt_3()
                    .child(div().flex_1())
                    .child(
                        Button::new("admin-cancel", t("Cancel"))
                            .disabled(self.applying())
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(DismissEvent))),
                    )
                    .when(self.form.is_none() && self.task.is_none(), |row| {
                        row.child(
                            Button::new("admin-retry", t("Reload"))
                                .style(ButtonStyle::Outlined)
                                .on_click(
                                    cx.listener(|this, _, window, cx| this.inspect(window, cx)),
                                ),
                        )
                    })
                    .when(self.form.is_some(), |row| {
                        row.child(
                            Button::new("admin-apply", t("Review change…"))
                                .disabled(!enabled)
                                .style(ButtonStyle::Filled)
                                .color(if destructive {
                                    Color::Error
                                } else {
                                    Color::Default
                                })
                                .on_click(
                                    cx.listener(|this, _, window, cx| this.submit(window, cx)),
                                ),
                        )
                    }),
            )
    }
}

#[cfg(all(test, target_os = "macos"))]
pub(super) fn visual(
    panel: &Entity<DatabasePanel>,
    source: &Source,
    workspace: &Entity<workspace::Workspace>,
    cx: &mut gpui::HeadlessAppContext,
    window: gpui::AnyWindowHandle,
    output: &std::path::Path,
) -> Result<()> {
    use crate::search::visual::{capture, pump};
    use anyhow::{Context as _, ensure};

    for (action, file, value) in [
        (
            Action::CreateTable,
            "admin-create-table",
            Some("order_items"),
        ),
        (Action::EditDatabase, "admin-edit-database", None),
        (
            Action::TruncateTable("orders".into()),
            "admin-truncate-table",
            Some("luma.orders"),
        ),
    ] {
        cx.update_window(window, |_, window, cx| {
            open(panel.clone(), source.clone(), action, window, cx);
        })?;
        pump(cx, |cx| {
            workspace
                .read(cx)
                .active_modal::<AdminDialog>(cx)
                .is_some_and(|dialog| dialog.read(cx).task.is_none())
        })?;
        let dialog = workspace
            .read_with(cx, |workspace, cx| {
                workspace.active_modal::<AdminDialog>(cx)
            })
            .context("Missing admin dialog")?;
        cx.update_window(window, |_, window, cx| {
            dialog.update(cx, |state, cx| -> Result<()> {
                ensure!(state.ready(), "Admin metadata failed: {:?}", state.error);
                let form = state.form.as_mut().context("Missing admin form")?;
                if let Some(value) = value {
                    form.editors()
                        .next()
                        .context("Missing admin input")?
                        .update(cx, |editor, cx| editor.set_text(value, window, cx));
                } else {
                    form.preview_collation()?;
                }
                if state.action == Action::CreateTable {
                    form.preview_columns(window, cx);
                }
                form.plan(cx)?;
                cx.notify();
                Ok(())
            })
        })??;
        capture(cx, window, output, file)?;
        dialog.update(cx, |_, cx| cx.emit(DismissEvent));
        pump(cx, |cx| {
            workspace.read(cx).active_modal::<AdminDialog>(cx).is_none()
        })?;
    }
    Ok(())
}
