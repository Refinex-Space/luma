use super::*;

struct Recipient {
    tab: WeakEntity<ShellTab>,
    generation: Uuid,
    title: String,
    production: bool,
    selected: bool,
}

impl Recipient {
    fn terminal(&self, cx: &App) -> Option<Entity<terminal::Terminal>> {
        let tab = self.tab.upgrade()?;
        let tab = tab.read(cx);
        if !tab.connected || tab.showing_previous || tab.generation != self.generation {
            return None;
        }
        let terminal = tab.view.read(cx).terminal().clone();
        let state = terminal.read(cx);
        if !state.has_active_pty_resources()
            || state
                .last_content
                .mode
                .contains(terminal::Modes::ALT_SCREEN)
        {
            return None;
        }
        Some(terminal)
    }
}

struct Batch {
    recipients: Vec<Recipient>,
    input: Entity<Editor>,
    error: Option<&'static str>,
}

impl EventEmitter<DismissEvent> for Batch {}
impl ModalView for Batch {}
impl Focusable for Batch {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.input.focus_handle(cx)
    }
}

fn valid_input(text: &str) -> bool {
    !text.trim().is_empty()
        && valid_label(text, 2048)
        && !server_core::policy::contains_credential(text)
}

pub(super) fn show(panel: Entity<ServerPanel>, window: &mut Window, cx: &mut App) {
    let owner = panel.read(cx).workspace.clone();
    window.defer(cx, move |window, cx| {
        let recipients = panel
            .read(cx)
            .terminals
            .iter()
            .filter_map(|(_, tab)| {
                let source = tab.upgrade()?;
                let state = source.read(cx);
                (state.connected && !state.showing_previous).then(|| Recipient {
                    tab: tab.clone(),
                    generation: state.generation,
                    title: state.title(),
                    production: state.instance.production,
                    selected: false,
                })
            })
            .collect();
        owner
            .update(cx, |workspace, cx| {
                if !workspace.has_active_modal(window, cx) {
                    workspace.toggle_modal(window, cx, |window, cx| Batch {
                        recipients,
                        input: connection::field("", t("Command"), window, cx),
                        error: None,
                    });
                }
            })
            .log_err();
    });
}

impl Batch {
    fn preview(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if connection::composing(&self.input, cx) {
            return;
        }
        let text = self.input.read(cx).text(cx);
        if !valid_input(&text) {
            self.error = Some(t(
                "Enter one line without credentials or control characters.",
            ));
            cx.notify();
            return;
        }
        let targets = self
            .recipients
            .iter()
            .filter(|target| target.selected)
            .collect::<Vec<_>>();
        if targets.len() < 2 {
            self.error = Some(t("Select at least two terminals."));
            cx.notify();
            return;
        }
        let names = targets
            .iter()
            .map(|target| target.title.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        let ids = targets
            .into_iter()
            .map(|target| target.generation)
            .collect::<Vec<_>>();
        let answer = window.prompt(
            PromptLevel::Warning,
            t("Insert into the selected terminals?"),
            Some(&format!(
                "{names}\n\n{text}\n\n{}",
                t("No Enter key will be sent.")
            )),
            &[t("Cancel"), t("Insert")],
            cx,
        );
        cx.spawn(async move |this, cx| {
            if answer.await != Ok(1) || this.upgrade().is_none() {
                return;
            }
            this.update(cx, |this, cx| {
                let selected = this
                    .recipients
                    .iter()
                    .filter(|target| target.selected)
                    .collect::<Vec<_>>();
                if this.input.read(cx).text(cx) != text
                    || !selected.iter().map(|target| target.generation).eq(ids)
                {
                    return;
                }
                // Resolve the entire selection before the first paste. A closed,
                // reconnected or full-screen terminal invalidates the whole batch.
                let Some(terminals) = selected
                    .iter()
                    .map(|target| target.terminal(cx))
                    .collect::<Option<Vec<_>>>()
                else {
                    this.error = Some(t("A selected terminal changed. Nothing was inserted."));
                    cx.notify();
                    return;
                };
                for terminal in terminals {
                    terminal.update(cx, |terminal, _| terminal.paste(&text));
                }
                cx.emit(DismissEvent);
            })
            .log_err();
        })
        .detach();
    }
}

impl Render for Batch {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let mut list = v_flex()
            .id("batch-terminal-list")
            .max_h(window.viewport_size().height * 0.4)
            .overflow_y_scroll();
        for target in &self.recipients {
            let generation = target.generation;
            list = list.child(
                h_flex().flex_none().min_w_0().w_full().child(
                    Button::new(generation, target.title.clone())
                        .toggle_state(target.selected)
                        .start_icon(
                            Icon::new(if target.selected {
                                IconName::Check
                            } else {
                                IconName::Circle
                            })
                            .size(IconSize::Small),
                        )
                        .color(if target.production {
                            Color::Warning
                        } else {
                            Color::Default
                        })
                        .truncate(true)
                        .tooltip(Tooltip::text(target.title.clone()))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if let Some(target) = this
                                .recipients
                                .iter_mut()
                                .find(|target| target.generation == generation)
                            {
                                target.selected = !target.selected;
                                this.error = None;
                                cx.notify();
                            }
                        })),
                ),
            );
        }
        v_flex()
            .w(px(520.).min(window.viewport_size().width * 0.94))
            .p_4()
            .gap_2()
            .elevation_3(cx)
            .key_context("SshBatch")
            .on_action(cx.listener(|_, _: &menu::Cancel, _, cx| cx.emit(DismissEvent)))
            .on_action(cx.listener(|this, _: &menu::Confirm, window, cx| this.preview(window, cx)))
            .child(
                Label::new(t("Insert into multiple terminals…")).weight(gpui::FontWeight::SEMIBOLD),
            )
            .child(
                Label::new(t("No Enter key will be sent."))
                    .size(LabelSize::Small)
                    .color(Color::Muted),
            )
            .child(list)
            .child(h_flex().child(connection::input(&self.input, cx)))
            .when_some(self.error, |view, error| {
                view.child(Label::new(error).color(Color::Error))
            })
            .child(
                h_flex()
                    .justify_end()
                    .gap_2()
                    .child(
                        Button::new("cancel-batch", t("Cancel"))
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(DismissEvent))),
                    )
                    .child(
                        Button::new("preview-batch", t("Preview"))
                            .style(ButtonStyle::Tinted(TintColor::Accent))
                            .on_click(cx.listener(|this, _, window, cx| this.preview(window, cx))),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn batch_input_never_contains_enter_or_credentials() {
        assert!(valid_input("systemctl status demo"));
        for text in [
            "",
            "  ",
            "pwd\n",
            "pwd\r",
            "token=synthetic",
            "\x1b[D",
            "\u{202e}whoami",
        ] {
            assert!(!valid_input(text));
        }
    }
}
