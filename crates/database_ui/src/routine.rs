use super::{DatabasePanel, connection::input, connection_target};
use database_core::{Actor, Operation, Page, RoutineSignature, Session, Source};
use editor::Editor;
use gpui::{
    DismissEvent, Entity, EventEmitter, FocusHandle, Focusable, KeyDownEvent, Subscription, Task,
};
use std::sync::Arc;
use ui::{
    Checkbox, ColumnWidthConfig, ContextMenu, PopoverMenu, SpinnerLabel, Table,
    TableInteractionState, Tooltip, prelude::*, t,
};
use util::ResultExt as _;
use workspace::{DismissDecision, ModalView};

struct Argument {
    editor: Entity<Editor>,
    null: bool,
}

struct RoutineDialog {
    panel: Entity<DatabasePanel>,
    session: Session,
    credential: bool,
    focus: FocusHandle,
    title: String,
    signature: Option<Arc<RoutineSignature>>,
    choices: Vec<Arc<RoutineSignature>>,
    fields: Vec<Argument>,
    task: Option<Task<()>>,
    error: Option<String>,
    result: Option<Arc<Page>>,
    output: Option<Arc<Page>>,
    output_interaction: Entity<TableInteractionState>,
    interaction: Entity<TableInteractionState>,
    _connection: Subscription,
}

pub(super) fn open(
    panel: Entity<DatabasePanel>,
    source: Source,
    name: String,
    kind: String,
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
                workspace.toggle_modal(window, cx, |window, cx| {
                    let label = if kind.eq_ignore_ascii_case("FUNCTION") {
                        t("Function")
                    } else {
                        t("Procedure")
                    };
                    let mut dialog = RoutineDialog {
                        title: format!("{label} · {name}"),
                        session,
                        credential,
                        focus: cx.focus_handle(),
                        signature: None,
                        choices: Vec::new(),
                        fields: Vec::new(),
                        error: None,
                        result: None,
                        output: None,
                        output_interaction: cx.new(|cx| TableInteractionState::new(cx)),
                        interaction: cx.new(|cx| TableInteractionState::new(cx)),
                        task: None,
                        _connection: cx.observe(&panel, |dialog: &mut RoutineDialog, _, cx| {
                            if !dialog.session.active() {
                                cx.emit(DismissEvent);
                            }
                        }),
                        panel,
                    };
                    dialog.request(Operation::RoutineSignature { name, kind }, window, cx);
                    dialog
                });
            })
            .log_err();
    });
}

impl RoutineDialog {
    fn request(&mut self, operation: Operation, window: &mut Window, cx: &mut Context<Self>) {
        let calling = matches!(operation, Operation::CallRoutine(_));
        if calling {
            for field in &self.fields {
                field
                    .editor
                    .update(cx, |editor, _| editor.set_read_only(true));
            }
        }
        let task = DatabasePanel::execute(
            self.session.clone(),
            self.credential,
            None,
            operation,
            Actor::User,
            false,
            window,
            cx,
        );
        self.error = None;
        self.task = Some(cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            this.update_in(cx, |this, window, cx| {
                this.task = None;
                if !this.session.active() {
                    cx.emit(DismissEvent);
                    return;
                }
                let declined = result
                    .as_ref()
                    .is_err_and(|error| error.to_string() == "Change not approved");
                if calling && !declined {
                    this.choices.clear();
                    this.fields.clear();
                    this.signature = None;
                    this.panel.update(cx, |panel, cx| {
                        panel.invalidate_metadata(this.session.source());
                        cx.notify();
                    });
                }
                match result {
                    Ok(mut page) if calling => {
                        this.output = page.routine_output.take().map(Arc::from);
                        this.result = Some(Arc::new(page));
                    }
                    Ok(page) => this.set_arguments(page, window, cx),
                    Err(error) => {
                        let message = error.to_string();
                        for field in &this.fields {
                            field
                                .editor
                                .update(cx, |editor, _| editor.set_read_only(false));
                        }
                        this.error = Some(t(&message).to_owned());
                    }
                }
                cx.notify();
            })
            .log_err();
        }));
        cx.notify();
    }

    fn set_arguments(&mut self, page: Page, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(signature) = page.routine {
            self.select_signature(signature, window, cx);
        } else if !page.routine_signatures.is_empty() {
            self.choices = page.routine_signatures;
        } else {
            self.error =
                Some(t("Cannot verify a unique routine signature and definition").to_owned());
        }
    }

    fn select_signature(
        &mut self,
        signature: Arc<RoutineSignature>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.task.is_some() || self.signature.as_ref() == Some(&signature) {
            return;
        }
        self.error = None;
        self.fields = signature
            .parameters()
            .iter()
            .filter(|parameter| parameter.takes_input())
            .map(|_| Argument {
                editor: cx.new(|cx| {
                    let mut editor = Editor::single_line(window, cx);
                    editor.set_show_edit_predictions(Some(false), window, cx);
                    editor
                }),
                null: false,
            })
            .collect();
        self.signature = Some(signature);
        cx.notify();
        if let Some(field) = self.fields.first() {
            field.editor.focus_handle(cx).focus(window, cx);
        }
    }

    fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(signature) = &self.signature else {
            return;
        };
        if self.task.is_some() || !self.session.active() {
            return;
        }
        let values = self
            .fields
            .iter()
            .map(|field| (!field.null).then(|| field.editor.read(cx).text(cx)))
            .collect();
        match signature.call(values) {
            Ok(operation) => self.request(operation, window, cx),
            Err(error) => {
                self.error = Some(t(&error.to_string()).to_owned());
                cx.notify();
            }
        }
    }

    fn key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let keystroke = &event.keystroke;
        if keystroke.key == "escape" && !keystroke.modifiers.modified() {
            cx.emit(DismissEvent);
        } else if keystroke.key == "tab"
            && keystroke.modifiers.number_of_modifiers() == u8::from(keystroke.modifiers.shift)
        {
            let mut handles = self
                .fields
                .iter()
                .filter(|field| !field.null)
                .map(|field| field.editor.focus_handle(cx))
                .collect::<Vec<_>>();
            if keystroke.modifiers.shift {
                handles.reverse();
            }
            let next = handles
                .iter()
                .position(|handle| handle.is_focused(window))
                .map_or(0, |index| index + 1);
            if let Some(handle) = handles.get(next).or_else(|| handles.first()) {
                handle.focus(window, cx);
            }
        } else {
            return;
        }
        cx.stop_propagation();
    }

    fn signature_menu(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let choices = self.choices.clone();
        let selected = self.signature.clone();
        let dialog = cx.weak_entity();
        let label = selected
            .as_ref()
            .map(|signature| signature.input_signature())
            .unwrap_or_else(|| t("Choose a routine signature").to_owned());
        PopoverMenu::new("routine-signatures")
            .trigger(
                Button::new("routine-signature", label)
                    .truncate(true)
                    .style(ButtonStyle::Outlined)
                    .end_icon(Icon::new(IconName::ChevronDown).size(IconSize::Small))
                    .disabled(self.task.is_some()),
            )
            .menu(move |window, cx| {
                Some(ContextMenu::build(window, cx, |mut menu, _, _| {
                    for signature in &choices {
                        let dialog = dialog.clone();
                        let signature = signature.clone();
                        menu = menu.toggleable_entry(
                            signature.input_signature(),
                            selected.as_ref() == Some(&signature),
                            IconPosition::Start,
                            None,
                            move |window, cx| {
                                dialog
                                    .update(cx, |dialog, cx| {
                                        dialog.select_signature(signature.clone(), window, cx);
                                    })
                                    .log_err();
                            },
                        );
                    }
                    menu
                }))
            })
    }

    fn grid(&self, page: Arc<Page>, output: bool, height: Pixels) -> impl IntoElement {
        let count = page.columns.len();
        let label = if output {
            t("Output parameters")
        } else {
            t("Results")
        };
        let mut result = v_flex().gap_1().child(
            h_flex()
                .gap_2()
                .child(Label::new(label).size(LabelSize::Small).color(Color::Muted))
                .when(count != 0, |row| {
                    row.child(
                        Label::new(format!("{} {}", page.rows.len(), t("rows")))
                            .size(LabelSize::Small),
                    )
                })
                .when(page.truncated, |row| {
                    row.child(Label::new(t("Truncated")).color(Color::Warning))
                }),
        );
        if count != 0 {
            let labels = page
                .columns
                .iter()
                .map(|name| Label::new(name.clone()).truncate())
                .collect();
            let mut table = Table::new(count)
                .interactable(if output {
                    &self.output_interaction
                } else {
                    &self.interaction
                })
                .header(labels)
                .striped();
            if count > 3 {
                table = table.width_config(ColumnWidthConfig::auto_with_table_width(px(
                    (count * 160) as f32,
                )));
            }
            result = result.child(div().h(height).overflow_hidden().child(table.uniform_list(
                if output {
                    "routine-outputs"
                } else {
                    "routine-results"
                },
                page.rows.len(),
                move |range, _, _| {
                    range
                        .filter_map(|index| page.rows.get(index))
                        .map(|values| {
                            values
                                .iter()
                                .map(|value| {
                                    let label = match value {
                                        Some(text) if text.is_empty() => {
                                            Label::new("\"\"").color(Color::Muted)
                                        }
                                        Some(text) => Label::new(text.clone()),
                                        None => Label::new("NULL").italic().color(Color::Muted),
                                    };
                                    label.single_line().truncate().into_any_element()
                                })
                                .collect()
                        })
                        .collect()
                },
            )));
        }
        result
    }
}

impl EventEmitter<DismissEvent> for RoutineDialog {}

impl ModalView for RoutineDialog {
    fn on_before_dismiss(&mut self, _: &mut Window, _: &mut Context<Self>) -> DismissDecision {
        DismissDecision::Dismiss(
            self.task.is_none() || self.signature.is_none() || !self.session.active(),
        )
    }

    fn fade_out_background(&self) -> bool {
        true
    }
}

impl Focusable for RoutineDialog {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Render for RoutineDialog {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let busy = self.task.is_some();
        let calling = busy && self.signature.is_some();
        let source = self.session.source();
        let mut view = v_flex()
            .elevation_2(cx)
            .track_focus(&self.focus)
            .capture_key_down(cx.listener(Self::key))
            .w((window.viewport_size().width - px(52.)).clamp(px(320.), px(610.)))
            .p_4()
            .gap_3()
            .child(
                h_flex()
                    .gap_2()
                    .child(super::connection::engine_icon(source.engine, cx))
                    .child(
                        Label::new(self.title.clone())
                            .weight(gpui::FontWeight::MEDIUM)
                            .truncate(),
                    ),
            )
            .child(
                Label::new(connection_target(source))
                    .size(LabelSize::Small)
                    .color(Color::Muted)
                    .truncate(),
            );
        if !self.choices.is_empty() {
            view = view.child(self.signature_menu(cx));
        }
        if let Some(signature) = &self.signature {
            let mut arguments = v_flex()
                .id("routine-arguments")
                .gap_2()
                .max_h((window.viewport_size().height - px(300.)).clamp(px(100.), px(320.)))
                .overflow_y_scroll();
            if signature.parameters().is_empty() {
                arguments = arguments.child(Label::new(t("No parameters")).color(Color::Muted));
            }
            let mut inputs = self.fields.iter().enumerate();
            for (position, parameter) in signature.parameters().iter().enumerate() {
                let description = format!(
                    "{} {} · {}",
                    parameter.mode(),
                    parameter.name(),
                    parameter.datatype()
                );
                let row = h_flex().flex_none().gap_2().child(
                    div()
                        .id(("parameter", position))
                        .w(px(190.))
                        .overflow_hidden()
                        .child(Label::new(description.clone()).truncate())
                        .tooltip(Tooltip::text(description)),
                );
                if !parameter.takes_input() {
                    arguments = arguments.child(
                        row.child(
                            Label::new(t("Output only"))
                                .size(LabelSize::Small)
                                .color(Color::Muted),
                        ),
                    );
                    continue;
                }
                let Some((index, field)) = inputs.next() else {
                    break;
                };
                arguments = arguments.child(
                    row.child(if field.null {
                        div()
                            .flex_1()
                            .child(Label::new("NULL").italic().color(Color::Muted))
                            .into_any_element()
                    } else {
                        input(&field.editor, cx).into_any_element()
                    })
                    .child(
                        Checkbox::new(("routine-null", index), field.null.into())
                            .label("NULL")
                            .disabled(busy)
                            .on_click(cx.listener(move |this, _, window, cx| {
                                if let Some(field) = this.fields.get_mut(index) {
                                    field.null = !field.null;
                                    if !field.null {
                                        field.editor.focus_handle(cx).focus(window, cx);
                                    }
                                    cx.notify();
                                }
                            })),
                    ),
                );
            }
            view = view.child(arguments);
        }
        let available = (window.viewport_size().height - px(340.)).clamp(px(108.), px(330.));
        view.when_some(self.result.clone(), |view, page| {
            let has_grid = !page.columns.is_empty() || page.truncated;
            let height = if has_grid && self.output.is_some() {
                available / 2.
            } else {
                available
            };
            view.child(
                h_flex()
                    .gap_2()
                    .child(Label::new(t("Routine completed")).color(Color::Success))
                    .when(page.affected != 0, |row| {
                        row.child(Label::new(format!(
                            "{} {}",
                            page.affected,
                            t("rows affected")
                        )))
                    }),
            )
            .when_some(self.output.clone(), |view, output| {
                let height = if output.rows.len() <= 1 {
                    px(76.).min(height)
                } else {
                    height
                };
                view.child(self.grid(output, true, height))
            })
            .when(has_grid, |view| view.child(self.grid(page, false, height)))
        })
        .when_some(self.error.clone(), |view, message| {
            view.child(Label::new(message).color(Color::Error))
        })
        .child(
            h_flex()
                .w_full()
                .gap_2()
                .border_t_1()
                .border_color(cx.theme().colors().border)
                .pt_3()
                .when(busy, |bar| {
                    bar.child(SpinnerLabel::new()).child(
                        Label::new(if calling {
                            t("Calling routine…")
                        } else {
                            t("Loading parameters…")
                        })
                        .color(Color::Muted),
                    )
                })
                .child(div().flex_1())
                .child(
                    Button::new("close-routine", t("Close"))
                        .disabled(calling)
                        .on_click(cx.listener(|_, _, _, cx| cx.emit(DismissEvent))),
                )
                .when(self.signature.is_some(), |bar| {
                    bar.child(
                        Button::new("review-routine", t("Review call…"))
                            .style(ButtonStyle::Filled)
                            .color(Color::Default)
                            .disabled(busy)
                            .on_click(cx.listener(|this, _, window, cx| this.submit(window, cx))),
                    )
                }),
        )
    }
}

#[cfg(test)]
pub(super) async fn test_call(
    panel: &Entity<DatabasePanel>,
    source: &Source,
    cx: &mut gpui::VisualTestContext,
) {
    let workspace = panel
        .read_with(cx, |panel, _| panel.workspace.upgrade())
        .expect("workspace");
    for (datatype, marker) in [("text", "test 'value' 🚀"), ("int4", "41")] {
        cx.update(|window, cx| {
            open(
                panel.clone(),
                source.clone(),
                "demo_echo".into(),
                "FUNCTION".into(),
                window,
                cx,
            );
        });
        cx.run_until_parked();
        let dialog = workspace
            .read_with(cx, |workspace, cx| {
                workspace.active_modal::<RoutineDialog>(cx)
            })
            .expect("routine dialog");
        if let Some(task) = dialog.update(cx, |dialog, _| dialog.task.take()) {
            task.await;
        }
        cx.run_until_parked();
        assert!(!cx.has_pending_prompt());
        dialog.update_in(cx, |dialog, window, cx| {
            assert_eq!(dialog.choices.len(), 2);
            assert!(dialog.fields.is_empty() && dialog.signature.is_none());
            dialog.submit(window, cx);
            assert!(dialog.task.is_none());
            let signature = dialog
                .choices
                .iter()
                .find(|signature| signature.input_signature() == format!("demo_echo({datatype})"))
                .expect("exact input signature")
                .clone();
            dialog.select_signature(signature, window, cx);
            assert_eq!(dialog.fields.len(), 1);
            let field = dialog.fields.first().expect("input");
            field
                .editor
                .update(cx, |editor, cx| editor.set_text(marker, window, cx));
        });
        for button in ["Cancel", "Apply once"] {
            dialog.update_in(cx, |dialog, window, cx| dialog.submit(window, cx));
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while !cx.has_pending_prompt() && std::time::Instant::now() < deadline {
                cx.run_until_parked();
                std::thread::yield_now();
            }
            let (_, text) = cx.pending_prompt().expect("one-time call approval");
            for expected in [
                "demo_echo",
                "FUNCTION",
                "public",
                datatype,
                marker,
                "irreversible",
            ] {
                assert!(text.contains(expected), "missing {expected} in approval");
            }
            if datatype == "int4" {
                assert!(
                    text.contains("INOUT \"amount\" int4") && text.contains("OUT \"doubled\" int4")
                );
                assert!(!text.contains("OUT \"doubled\" int4 ="));
            } else {
                assert!(text.contains("message"));
            }
            cx.simulate_prompt_answer(button);
            if let Some(task) = dialog.update(cx, |dialog, _| dialog.task.take()) {
                task.await;
            }
            cx.run_until_parked();
            dialog.read_with(cx, |dialog, _| {
                if button == "Cancel" {
                    assert!(dialog.result.is_none() && dialog.signature.is_some());
                    assert_eq!(dialog.error.as_deref(), Some(t("Change not approved")));
                    return;
                }
                let result = dialog.result.as_ref().expect("function result");
                if datatype == "int4" {
                    assert!(result.rows.is_empty());
                    let output = dialog.output.as_ref().expect("named outputs");
                    assert_eq!(output.columns, ["amount", "doubled"]);
                    assert_eq!(
                        output.rows,
                        [[Some("42".to_owned()), Some("82".to_owned())]]
                    );
                } else {
                    assert_eq!(result.rows, [[Some(marker.to_owned())]]);
                    assert!(dialog.output.is_none());
                }
                assert!(dialog.signature.is_none());
            });
        }
        dialog.update(cx, |_, cx| cx.emit(DismissEvent));
        cx.run_until_parked();
    }
}

#[cfg(all(test, target_os = "macos"))]
pub(super) fn visual_form(
    workspace: &Entity<workspace::Workspace>,
    window: &mut Window,
    cx: &mut App,
) -> bool {
    let Some(dialog) = workspace.read(cx).active_modal::<RoutineDialog>(cx) else {
        return false;
    };
    dialog.update(cx, |view, cx| {
        if view.task.is_some() || view.fields.len() != 2 {
            return false;
        }
        for (field, value) in view.fields.iter().zip(["1", "41"]) {
            field
                .editor
                .update(cx, |editor, cx| editor.set_text(value, window, cx));
        }
        true
    })
}
