use super::{DatabasePanel, connection, connection_target, read_secret};
use anyhow::{Context as _, Result};
use database_core::{
    Actor, Session, Source,
    redis_key::{self, Change, Inspection, Plan},
};
use editor::{Editor, EditorEvent};
use gpui::{
    DismissEvent, Entity, EventEmitter, FocusHandle, Focusable, KeyDownEvent, PromptLevel,
    Subscription, Task,
};
use gpui_tokio::Tokio;
use std::{sync::Arc, time::Duration};
use ui::{SpinnerLabel, prelude::*, t};
use util::ResultExt as _;
use workspace::{DismissDecision, ModalView};

pub(super) fn open(
    panel: Entity<DatabasePanel>,
    source: Source,
    key: String,
    window: &mut Window,
    cx: &mut App,
) {
    let workspace = panel.read(cx).workspace.clone();
    let Ok((session, credential)) = panel.read(cx).tree_session(&source) else {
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
                    let mut dialog = KeyDialog {
                        session,
                        credential,
                        key,
                        focus: cx.focus_handle(),
                        inspection: None,
                        draft: None,
                        error: None,
                        task: None,
                        clock: None,
                        _connection: cx.observe(&panel, |this: &mut KeyDialog, _, cx| {
                            if !this.session.active() {
                                cx.emit(DismissEvent);
                            }
                        }),
                        panel,
                    };
                    dialog.load(window, cx);
                    dialog
                });
            })
            .log_err();
    });
}

struct KeyDialog {
    panel: Entity<DatabasePanel>,
    session: Session,
    credential: bool,
    key: String,
    focus: FocusHandle,
    inspection: Option<Arc<Inspection>>,
    draft: Option<Draft>,
    error: Option<String>,
    task: Option<Task<()>>,
    clock: Option<Task<()>>,
    _connection: Subscription,
}

#[derive(Clone, Copy, PartialEq)]
enum Action {
    Update(usize),
    Insert,
    Remove(usize),
    Expire,
    Persist,
    Rename,
    Delete,
}

impl Action {
    fn label(self, kind: &str) -> &'static str {
        match self {
            Self::Update(_) if kind == "zset" => t("Edit score"),
            Self::Update(_) => t("Edit Value"),
            Self::Insert => match kind {
                "hash" => t("Add field"),
                "stream" => t("Append entry"),
                "list" => t("Append value"),
                _ => t("Add member"),
            },
            Self::Remove(_) => match kind {
                "hash" => t("Delete field"),
                "stream" => t("Delete entry"),
                _ => t("Remove member"),
            },
            Self::Expire => t("Set expiration…"),
            Self::Persist => t("Remove expiration…"),
            Self::Rename => t("Rename key…"),
            Self::Delete => t("Delete key…"),
        }
    }

    fn deleting(self) -> bool {
        matches!(self, Self::Remove(_) | Self::Delete)
    }
}

struct Input {
    label: &'static str,
    editor: Entity<Editor>,
    _subscription: Subscription,
}

impl Input {
    fn new(
        label: &'static str,
        value: &str,
        multiline: bool,
        window: &mut Window,
        cx: &mut Context<KeyDialog>,
    ) -> Self {
        let editor = cx.new(|cx| {
            let mut editor = if multiline {
                Editor::auto_height(3, 6, window, cx)
            } else {
                Editor::single_line(window, cx)
            };
            editor.set_show_edit_predictions(Some(false), window, cx);
            if !value.is_empty() {
                editor.set_text(value.to_owned(), window, cx);
            }
            editor
        });
        let subscription = cx.subscribe(&editor, |_, _, event, cx| {
            if matches!(event, EditorEvent::Edited { .. }) {
                cx.notify();
            }
        });
        Self {
            label,
            editor,
            _subscription: subscription,
        }
    }
}

struct Draft {
    action: Action,
    field: Option<Input>,
    value: Option<Input>,
}

impl Draft {
    fn inputs(&self) -> impl Iterator<Item = &Input> {
        self.field.iter().chain(&self.value)
    }

    fn text(input: &Option<Input>, cx: &App) -> String {
        input
            .as_ref()
            .map(|input| input.editor.read(cx).text(cx))
            .unwrap_or_default()
    }

    fn plan(&self, inspection: &Arc<Inspection>, cx: &App) -> Result<Plan> {
        let value = Self::text(&self.value, cx);
        inspection.plan(match self.action {
            Action::Update(row) => Change::Update { row, value },
            Action::Insert => Change::Insert {
                field: Self::text(&self.field, cx),
                value,
            },
            Action::Remove(row) => Change::Remove(row),
            Action::Expire => {
                Change::Expire(value.parse().context("Enter 1 to 2147483647 seconds")?)
            }
            Action::Persist => Change::Persist,
            Action::Rename => Change::Rename(value),
            Action::Delete => Change::Delete,
        })
    }

    fn confirmation(&self, cx: &App) -> String {
        if self.action.deleting() {
            Self::text(&self.value, cx)
        } else {
            String::new()
        }
    }
}

impl KeyDialog {
    fn applying(&self) -> bool {
        self.task.is_some() && self.inspection.is_some()
    }

    fn load(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.task.is_some() {
            return;
        }
        self.inspection = None;
        self.draft = None;
        self.clock = None;
        self.error = None;
        let session = self.session.clone();
        let key = self.key.clone();
        let secret = read_secret(&session, self.credential, cx);
        #[cfg(test)]
        let audit = cx.global::<crate::tests::Audit>().0.clone();
        #[cfg(not(test))]
        let audit = paths::database_dir().join("database-audit.log");
        self.task = Some(cx.spawn_in(window, async move |this, cx| {
            let result = async {
                let secret = secret.await?;
                cx.update(|_, cx| {
                    Tokio::spawn_result(
                        cx,
                        redis_key::inspect(session, Actor::User, key, audit, secret),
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
                        if inspection.ttl().is_some() {
                            this.clock = Some(cx.spawn(async move |this, cx| {
                                loop {
                                    cx.background_executor().timer(Duration::from_secs(1)).await;
                                    let running = this.update(cx, |dialog, cx| {
                                        cx.notify();
                                        dialog
                                            .inspection
                                            .as_ref()
                                            .and_then(|key| key.ttl())
                                            .is_some_and(|ttl| !ttl.is_zero())
                                    });
                                    if !matches!(running, Ok(true)) {
                                        break;
                                    }
                                }
                            }));
                        }
                        this.inspection = Some(inspection);
                        this.reset(window, cx);
                    }
                    Err(error) => this.error = Some(t(&error.to_string()).to_owned()),
                }
                cx.notify();
            })
            .log_err();
        }));
        cx.notify();
    }

    fn kind(&self) -> &str {
        self.inspection
            .as_ref()
            .and_then(|key| key.page().redis_type.as_deref())
            .unwrap_or_default()
    }

    fn reset(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.draft = None;
        self.focus.focus(window, cx);
        if self.kind() == "string" {
            self.edit(Action::Update(0), window, cx);
        }
        cx.notify();
    }

    fn edit(&mut self, action: Action, window: &mut Window, cx: &mut Context<Self>) {
        let Some(inspection) = &self.inspection else {
            return;
        };
        if self.task.is_some() || inspection.read_only_reason().is_some() {
            return;
        }
        let kind = self.kind();
        let field =
            if action == Action::Insert && matches!(kind, "hash" | "set" | "zset" | "stream") {
                let label = if matches!(kind, "hash" | "stream") {
                    t("Field")
                } else {
                    t("Member")
                };
                Some(Input::new(label, "", false, window, cx))
            } else {
                None
            };
        let value = match action {
            Action::Persist => None,
            Action::Rename => Some(Input::new(t("New key name"), &self.key, false, window, cx)),
            Action::Expire => Some(Input::new(t("TTL in seconds"), "", false, window, cx)),
            Action::Remove(_) | Action::Delete => Some(Input::new(
                t("Enter the exact Redis key to confirm deletion"),
                "",
                false,
                window,
                cx,
            )),
            Action::Insert if kind == "set" => None,
            Action::Update(_) | Action::Insert => {
                let initial = match action {
                    Action::Update(row) => inspection
                        .page()
                        .rows
                        .get(row)
                        .and_then(|row| row.last())
                        .and_then(Option::as_deref)
                        .unwrap_or_default(),
                    _ => "",
                };
                if kind == "zset" {
                    Some(Input::new(t("Score"), initial, false, window, cx))
                } else {
                    Some(Input::new(t("Value"), initial, true, window, cx))
                }
            }
        };
        let draft = Draft {
            action,
            field,
            value,
        };
        if let Some(input) = draft.inputs().next() {
            input.editor.focus_handle(cx).focus(window, cx);
        } else {
            self.focus.focus(window, cx);
        }
        self.draft = Some(draft);
        cx.notify();
    }

    fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (Some(inspection), Some(draft)) = (&self.inspection, &self.draft) else {
            return;
        };
        if self.task.is_some() || !self.session.active() {
            return;
        }
        let Ok(plan) = draft.plan(inspection, cx) else {
            return;
        };
        let confirmation = draft.confirmation(cx);
        if plan.confirmation().is_some_and(|name| name != confirmation) {
            return;
        }
        let message = format!(
            "Redis · {}\n{}\n{}\n\n{}",
            draft.action.label(self.kind()),
            connection_target(self.session.source()),
            impact(draft.action, inspection),
            plan.preview()
        );
        let response = window.prompt(
            PromptLevel::Critical,
            t("Review database change"),
            Some(&message),
            &[t("Cancel"), t("Apply once")],
            cx,
        );
        for input in draft.inputs() {
            input
                .editor
                .update(cx, |editor, _| editor.set_read_only(true));
        }
        let renamed = (draft.action == Action::Rename).then(|| Draft::text(&draft.value, cx));
        let deleted = draft.action == Action::Delete
            || (matches!(draft.action, Action::Remove(_))
                && inspection.length() == 1
                && self.kind() != "stream");
        self.task = Some(cx.spawn_in(window, async move |this, cx| {
            let approved = response.await == Ok(1);
            let result = async {
                cx.update(|_, cx| Tokio::spawn_result(cx, plan.execute(confirmation, approved)))?
                    .await
            }
            .await;
            this.update_in(cx, |this, window, cx| {
                this.task = None;
                if !this.session.active() {
                    cx.emit(DismissEvent);
                    return;
                }
                if approved {
                    this.panel.update(cx, |panel, cx| {
                        panel.schema_changed(this.session.source(), window, cx);
                        if panel.selected == Some(this.session.source().id) {
                            panel.sync_search(window, cx);
                            if let Some(search) = &panel.search
                                && search.read(cx).filtering()
                            {
                                search.update(cx, |search, cx| search.restart(window, cx));
                            }
                        }
                    });
                }
                match result {
                    Ok(()) if deleted => cx.emit(DismissEvent),
                    Ok(()) => {
                        if let Some(name) = renamed {
                            this.key = name;
                        }
                        this.load(window, cx);
                    }
                    Err(error) if !approved && error.to_string() == "Change not approved" => {
                        if let Some(draft) = &this.draft {
                            for input in draft.inputs() {
                                input
                                    .editor
                                    .update(cx, |editor, _| editor.set_read_only(false));
                            }
                        }
                    }
                    Err(error) => {
                        this.error = Some(t(&error.to_string()).to_owned());
                        this.draft = None;
                        this.inspection = None;
                        this.clock = None;
                    }
                }
                cx.notify();
            })
            .log_err();
        }));
        cx.notify();
    }
}

fn impact(action: Action, inspection: &Inspection) -> &'static str {
    match action {
        Action::Delete => t("Permanently deletes this key and all its values."),
        Action::Remove(_) if inspection.page().redis_type.as_deref() == Some("stream") => {
            t("Permanently deletes the entire stream entry.")
        }
        Action::Remove(_) if inspection.length() == 1 => {
            t("Removing the last member also deletes the key.")
        }
        Action::Remove(_) => t("Permanently removes this field or member."),
        Action::Expire => t("The key and all its values will be deleted when the timer expires."),
        Action::Persist => t("This key will no longer expire."),
        Action::Rename => t("The existing expiration is preserved. The new key must be unused."),
        _ => t("Keeps the current expiration. This change may be irreversible."),
    }
}

impl EventEmitter<DismissEvent> for KeyDialog {}

impl ModalView for KeyDialog {
    fn on_before_dismiss(&mut self, _: &mut Window, _: &mut Context<Self>) -> DismissDecision {
        DismissDecision::Dismiss(!self.applying() || !self.session.active())
    }

    fn fade_out_background(&self) -> bool {
        true
    }
}

impl Focusable for KeyDialog {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl KeyDialog {
    fn keyboard(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let key = &event.keystroke;
        match key.key.as_str() {
            "escape" if !key.modifiers.modified() => {
                if !self.applying() {
                    if self.draft.as_ref().is_some_and(|draft| {
                        draft.action != Action::Update(0) || self.kind() != "string"
                    }) {
                        self.reset(window, cx);
                    } else {
                        cx.emit(DismissEvent);
                    }
                }
            }
            "tab" if key.modifiers.number_of_modifiers() == u8::from(key.modifiers.shift) => {
                let Some(draft) = &self.draft else { return };
                let mut handles = draft
                    .inputs()
                    .map(|input| input.editor.focus_handle(cx))
                    .collect::<Vec<_>>();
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
            }
            _ => return,
        }
        cx.stop_propagation();
    }

    fn button(&self, action: Action, cx: &mut Context<Self>) -> Button {
        let index = match action {
            Action::Update(index) | Action::Remove(index) => index,
            _ => 0,
        };
        let label = action.label(self.kind());
        Button::new((label, index), label)
            .disabled(self.task.is_some())
            .color(if action.deleting() {
                Color::Error
            } else {
                Color::Default
            })
            .on_click(cx.listener(move |this, _, window, cx| this.edit(action, window, cx)))
    }

    fn table(&self, inspection: &Inspection, cx: &mut Context<Self>) -> impl IntoElement {
        let page = inspection.page();
        let kind = self.kind();
        let writable = inspection.read_only_reason().is_none();
        let cell = |column: usize| {
            let cell = div().min_w_0();
            if column + 1 == page.columns.len() {
                cell.flex_1()
            } else {
                cell.flex_none()
                    .w(relative(if kind == "stream" { 0.24 } else { 0.34 }))
            }
        };
        let mut table = v_flex()
            .flex_none()
            .rounded_md()
            .bg(cx.theme().colors().editor_background)
            .child(
                h_flex()
                    .px_2()
                    .py_1()
                    .gap_2()
                    .children(page.columns.iter().enumerate().map(|(index, column)| {
                        cell(index)
                            .debug_selector(|| format!("redis-column-{index}"))
                            .child(
                                Label::new(t(column).to_owned())
                                    .size(LabelSize::Small)
                                    .color(Color::Muted),
                            )
                    }))
                    .when(writable && kind != "string", |row| {
                        row.child(self.button(Action::Insert, cx).style(ButtonStyle::Outlined))
                    }),
            );
        for (index, row) in page.rows.iter().enumerate() {
            table = table.child(
                h_flex()
                    .px_2()
                    .py_1()
                    .gap_2()
                    .border_t_1()
                    .border_color(cx.theme().colors().border_variant)
                    .children(row.iter().enumerate().map(|(column, value)| {
                        let value = value.as_deref().unwrap_or_default();
                        let value = if value.is_empty() { "\"\"" } else { value };
                        cell(column)
                            .id(("redis-cell", index * 4 + column))
                            .debug_selector(|| format!("redis-cell-{index}-{column}"))
                            .max_h(rems(6.))
                            .overflow_scroll()
                            .child(Label::new(value.to_owned()).buffer_font(cx))
                    }))
                    .when(
                        writable && matches!(kind, "hash" | "list" | "zset"),
                        |row| row.child(self.button(Action::Update(index), cx)),
                    )
                    .when(
                        writable && matches!(kind, "hash" | "set" | "zset" | "stream"),
                        |row| row.child(self.button(Action::Remove(index), cx)),
                    ),
            );
        }
        table
    }
}

impl Render for KeyDialog {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let source = self.session.source();
        let mut body = v_flex()
            .id("redis-scroll")
            .max_h((window.viewport_size().height - px(280.)).clamp(px(120.), px(580.)))
            .overflow_y_scroll()
            .gap_3();
        let mut enabled = false;
        let mut back = false;
        let mut deleting = false;
        if let Some(inspection) = &self.inspection {
            let kind = self.kind();
            let ttl = match inspection.ttl() {
                None => t("No expiration").to_owned(),
                Some(value) => format!("{} s", value.as_secs_f64().ceil()),
            };
            let writable = inspection.read_only_reason().is_none();
            let show_actions = writable
                && (self.draft.is_none()
                    || (kind == "string"
                        && self
                            .draft
                            .as_ref()
                            .is_some_and(|draft| draft.action == Action::Update(0))));
            body = body.child(
                h_flex()
                    .flex_none()
                    .gap_2()
                    .flex_wrap()
                    .child(Label::new(kind.to_ascii_uppercase()).color(Color::Accent))
                    .child(Label::new("·").color(Color::Muted))
                    .child(Label::new(format!(
                        "{} {}{}",
                        t("Length"),
                        inspection.length(),
                        if kind == "string" { " B" } else { "" },
                    )))
                    .child(Label::new("·").color(Color::Muted))
                    .child(Label::new(format!("TTL {ttl}")))
                    .when(show_actions, |row| {
                        row.child(div().flex_1())
                            .child(self.button(Action::Expire, cx))
                            .when(inspection.ttl().is_some(), |row| {
                                row.child(self.button(Action::Persist, cx))
                            })
                            .child(self.button(Action::Rename, cx))
                            .child(self.button(Action::Delete, cx))
                    }),
            );
            if let Some(reason) = inspection.read_only_reason() {
                body = body.child(Label::new(t(reason)).color(Color::Warning));
            }
            if let Some(draft) = &self.draft {
                let action = draft.action;
                deleting = action.deleting();
                back = !matches!(action, Action::Update(0)) || kind != "string";
                if back {
                    let title = match action {
                        Action::Update(index) | Action::Remove(index) if kind == "list" => {
                            format!("{} · [{index}]", action.label(kind))
                        }
                        Action::Update(index) | Action::Remove(index) => {
                            let field = inspection
                                .page()
                                .rows
                                .get(index)
                                .and_then(|row| row.first())
                                .and_then(Option::as_deref)
                                .unwrap_or_default();
                            format!("{} · {field}", action.label(kind))
                        }
                        _ => action.label(kind).trim_end_matches('…').to_owned(),
                    };
                    body = body.child(Label::new(title).weight(gpui::FontWeight::MEDIUM));
                }
                body = body.child(
                    Label::new(impact(action, inspection))
                        .size(LabelSize::Small)
                        .color(if deleting { Color::Error } else { Color::Muted }),
                );
                for input in draft.inputs() {
                    body = body.child(
                        v_flex()
                            .flex_none()
                            .gap_1()
                            .child(Label::new(input.label).size(LabelSize::Small))
                            .child(h_flex().child(connection::input(&input.editor, cx))),
                    );
                }
                let plan = draft.plan(inspection, cx);
                enabled = self.task.is_none()
                    && plan.as_ref().is_ok_and(|plan| {
                        plan.confirmation()
                            .is_none_or(|target| target == draft.confirmation(cx))
                    });
                body = body.child(
                    div()
                        .id("redis-preview")
                        .w_full()
                        .flex_none()
                        .max_h(rems(6.))
                        .overflow_scroll()
                        .px_2()
                        .py_1()
                        .rounded_md()
                        .bg(cx.theme().colors().editor_background)
                        .child(match plan {
                            Ok(plan) => Label::new(plan.preview().to_owned()).buffer_font(cx),
                            Err(error) => {
                                Label::new(t(&error.to_string()).to_owned()).color(Color::Muted)
                            }
                        }),
                );
            } else {
                body = body.child(self.table(inspection, cx));
            }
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
        v_flex()
            .id("redis-key")
            .elevation_2(cx)
            .track_focus(&self.focus)
            .capture_key_down(cx.listener(Self::keyboard))
            .w((window.viewport_size().width - px(52.)).clamp(px(290.), px(680.)))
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
                                div()
                                    .id("redis-name")
                                    .flex_1()
                                    .min_w_0()
                                    .overflow_x_scroll()
                                    .child(
                                        Label::new(self.key.clone())
                                            .weight(gpui::FontWeight::MEDIUM)
                                            .buffer_font(cx),
                                    ),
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
                    .flex_wrap()
                    .border_t_1()
                    .border_color(cx.theme().colors().border)
                    .pt_3()
                    .child(
                        Button::new("redis-reload", t("Reload"))
                            .disabled(self.task.is_some())
                            .on_click(cx.listener(|this, _, window, cx| this.load(window, cx))),
                    )
                    .child(div().flex_1())
                    .when(back, |row| {
                        row.child(
                            Button::new("redis-back", t("Back"))
                                .disabled(self.applying())
                                .on_click(
                                    cx.listener(|this, _, window, cx| this.reset(window, cx)),
                                ),
                        )
                    })
                    .child(
                        Button::new("redis-close", t("Close"))
                            .disabled(self.applying())
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(DismissEvent))),
                    )
                    .when(self.draft.is_some(), |row| {
                        row.child(
                            Button::new("redis-apply", t("Review change…"))
                                .style(ButtonStyle::Filled)
                                .color(if deleting {
                                    Color::Error
                                } else {
                                    Color::Default
                                })
                                .disabled(!enabled)
                                .on_click(
                                    cx.listener(|this, _, window, cx| this.submit(window, cx)),
                                ),
                        )
                    }),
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
    for (key, value, file) in [
        ("store:customer:42", "Chengdu", "redis-hash"),
        ("store:customer:265", "active", "redis-string"),
    ] {
        cx.update_window(window, |_, window, cx| {
            open(panel.clone(), source.clone(), key.to_owned(), window, cx);
        })?;
        pump(cx, |cx| {
            workspace
                .read(cx)
                .active_modal::<KeyDialog>(cx)
                .is_some_and(|dialog| dialog.read(cx).task.is_none())
        })?;
        let dialog = workspace
            .read_with(cx, |workspace, cx| workspace.active_modal::<KeyDialog>(cx))
            .context("Missing Redis dialog")?;
        dialog.read_with(cx, |dialog, _| {
            let inspection = dialog.inspection.as_ref().context("Redis preview failed")?;
            anyhow::ensure!(
                inspection.read_only_reason().is_none()
                    && inspection
                        .page()
                        .rows
                        .iter()
                        .flatten()
                        .flatten()
                        .any(|cell| cell == value),
                "Redis content mismatch"
            );
            Ok(())
        })?;
        capture(cx, window, output, file)?;
        let (action, draft, preview) = if value == "Chengdu" {
            (Action::Update(0), "Shanghai", "redis-field")
        } else {
            (Action::Expire, "3600", "redis-expire")
        };
        cx.update_window(window, |_, window, cx| {
            dialog.update(cx, |dialog, cx| {
                dialog.edit(action, window, cx);
                if let Some(input) = dialog.draft.as_ref().and_then(|draft| draft.value.as_ref()) {
                    input
                        .editor
                        .update(cx, |editor, cx| editor.set_text(draft, window, cx));
                }
            });
        })?;
        capture(cx, window, output, preview)?;
        cx.update_window(window, |_, window, cx| {
            dialog.update(cx, |dialog, cx| dialog.edit(Action::Delete, window, cx));
        })?;
        capture(cx, window, output, &format!("{file}-delete"))?;
        cx.update_window(window, |_, window, cx| {
            workspace.update(cx, |workspace, cx| workspace.hide_modal(window, cx));
        })?;
        cx.run_until_parked();
    }
    Ok(())
}

#[cfg(test)]
mod tests;
