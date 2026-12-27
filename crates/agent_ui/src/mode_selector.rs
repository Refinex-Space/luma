use acp_thread::AgentSessionModes;
use agent_client_protocol::v2::schema as acp;
use gpui::{Context, Entity, WeakEntity, Window, prelude::*};
use itertools::Itertools as _;
use language_model_selector::selector_trigger;

use std::rc::Rc;
use ui::{
    ContextMenu, ContextMenuEntry, KeyBinding, PopoverMenu, PopoverMenuHandle, Tooltip, prelude::*,
};

use crate::config_options::{AcpSettingChange, ChangeStatus, setting_result};
use crate::{CycleModeSelector, ToggleProfileSelector, ui::documentation_aside_side};

pub struct ModeSelector {
    connection: Rc<dyn AgentSessionModes>,
    pub(super) change: Entity<AcpSettingChange>,
    menu_handle: PopoverMenuHandle<ContextMenu>,
}

impl ModeSelector {
    pub fn new(connection: Rc<dyn AgentSessionModes>, cx: &mut Context<Self>) -> Self {
        let change = cx.new(|_| AcpSettingChange::default());
        cx.observe(&change, |this, change, cx| {
            if change.read(cx).blocked(cx).is_some() {
                this.menu_handle.hide(cx);
            }
            cx.notify();
        })
        .detach();
        Self {
            connection,
            change,
            menu_handle: PopoverMenuHandle::default(),
        }
    }

    pub fn menu_handle(&self) -> PopoverMenuHandle<ContextMenu> {
        self.menu_handle.clone()
    }

    pub fn cycle_mode(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        let all_modes = self.connection.all_modes();
        if all_modes.is_empty() {
            return;
        }

        let current_mode = self.connection.current_mode();

        let current_index = all_modes
            .iter()
            .position(|mode| mode.value == current_mode)
            .unwrap_or(0);

        if let Some(next_mode) = all_modes.get((current_index + 1) % all_modes.len()) {
            self.set_mode(next_mode.value.clone(), cx);
        }
    }

    pub fn mode(&self) -> acp::SessionConfigValueId {
        self.connection.current_mode()
    }

    fn offered_mode(
        &self,
        id: &acp::SessionConfigValueId,
    ) -> Option<acp::SessionConfigSelectOption> {
        self.connection
            .all_modes()
            .into_iter()
            .filter(|entry| &entry.value == id)
            .exactly_one()
            .ok()
    }

    pub fn set_mode(&mut self, mode: acp::SessionConfigValueId, cx: &mut Context<Self>) {
        if self.change.read(cx).blocked(cx).is_some() {
            return;
        }
        let Some(selected) = self.offered_mode(&mode) else {
            return;
        };
        self.change.update(cx, |change, cx| {
            change.begin(format!("{} · {}", ui::t("Mode"), selected.name), cx)
        });
        let task = self.connection.set_mode(mode.clone(), cx);
        cx.spawn(async move |this: WeakEntity<ModeSelector>, cx| {
            let result = setting_result(task, cx.background_executor()).await;
            if let Some(this) = this.upgrade() {
                this.update(cx, |this, cx| {
                    let status = match result {
                        Ok(())
                            if this.connection.current_mode() == mode
                                && this.offered_mode(&mode).is_some() =>
                        {
                            ChangeStatus::Confirmed
                        }
                        Ok(()) => ChangeStatus::Unconfirmed,
                        Err(status) => status,
                    };
                    this.change
                        .update(cx, |change, cx| change.finish_mode(mode, status, cx));
                });
            }
        })
        .detach();
    }

    fn build_context_menu(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<ContextMenu> {
        let weak_self = cx.weak_entity();

        ContextMenu::build(window, cx, move |mut menu, _window, cx| {
            let all_modes = self.connection.all_modes();
            let current_mode = self.connection.current_mode();

            let side = documentation_aside_side(cx);

            for mode in all_modes {
                let is_selected = &mode.value == &current_mode;
                let entry = ContextMenuEntry::new(mode.name.clone())
                    .icon(IconName::AgentHand)
                    .icon_size(IconSize::Medium)
                    .icon_color(if is_selected {
                        Color::Accent
                    } else {
                        Color::Muted
                    })
                    .toggleable(IconPosition::End, is_selected);

                let entry = if let Some(description) = &mode.description {
                    entry.documentation_aside(side, {
                        let description = description.clone();

                        move |_| Label::new(description.clone()).into_any_element()
                    })
                } else {
                    entry
                };

                menu.push_item(entry.handler({
                    let mode_id = mode.value;
                    let weak_self = weak_self.clone();
                    move |_window, cx| {
                        weak_self
                            .update(cx, |this, cx| {
                                this.set_mode(mode_id.clone(), cx);
                            })
                            .ok();
                    }
                }));
            }

            menu.key_context("ModeSelector")
        })
    }
}

impl Render for ModeSelector {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let current_mode_id = self.connection.current_mode();
        let current_mode_name = self
            .connection
            .all_modes()
            .iter()
            .find(|mode| mode.value == current_mode_id)
            .map(|mode| mode.name.clone())
            .unwrap_or_else(|| ui::t("Unknown").into());

        let this = cx.weak_entity();

        let blocked = self.change.read(cx).blocked(cx);
        let trigger_button = selector_trigger(
            "mode-selector-trigger",
            current_mode_name.clone(),
            Icon::new(IconName::AgentHand).color(Color::Muted),
            self.menu_handle.is_deployed(),
            px(128.),
            cx,
        )
        .aria_description(blocked.unwrap_or_else(|| ui::t("Change Mode")))
        .when(blocked.is_some(), |button| button.opacity(0.6))
        .disabled(blocked.is_some());

        PopoverMenu::new("mode-selector")
            .trigger_with_tooltip(
                trigger_button,
                Tooltip::element({
                    move |_window, cx| {
                        if let Some(reason) = blocked {
                            return v_flex().child(Label::new(reason)).into_any();
                        }
                        v_flex()
                            .gap_1()
                            .max_w(rems(24.))
                            .child(Label::new(current_mode_name.clone()).line_clamp(3))
                            .child(
                                h_flex()
                                    .gap_2()
                                    .justify_between()
                                    .child(Label::new(ui::t("Change Mode")))
                                    .child(KeyBinding::for_action(&ToggleProfileSelector, cx)),
                            )
                            .child(
                                h_flex()
                                    .pt_1()
                                    .gap_2()
                                    .border_t_1()
                                    .border_color(cx.theme().colors().border_variant)
                                    .justify_between()
                                    .child(Label::new(ui::t("Cycle Through Modes")))
                                    .child(KeyBinding::for_action(&CycleModeSelector, cx)),
                            )
                            .into_any()
                    }
                }),
            )
            .anchor(gpui::Anchor::BottomRight)
            .with_handle(self.menu_handle.clone())
            .offset(gpui::Point {
                x: px(0.0),
                y: px(-2.0),
            })
            .menu(move |window, cx| {
                let this = this.upgrade()?;
                if this.read(cx).change.read(cx).blocked(cx).is_some() {
                    return None;
                }
                Some(this.update(cx, |this, cx| this.build_context_menu(window, cx)))
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{App, Task, TestAppContext};
    use std::cell::RefCell;

    #[gpui::test]
    fn acp_legacy_mode_is_never_inherited_by_another_session(cx: &mut TestAppContext) {
        let session_modes = Rc::new(TestSessionModes::new());
        let selector = cx.new(|cx| ModeSelector::new(session_modes.clone(), cx));
        let other = cx.new(|cx| ModeSelector::new(Rc::new(TestSessionModes::new()), cx));
        let (send, response) = futures::channel::oneshot::channel();
        *session_modes.next_response.borrow_mut() = Some(response);
        selector.update(cx, |selector, cx| {
            selector.set_mode("manual".into(), cx);
            selector.set_mode("ask".into(), cx);
            assert!(!selector.change.read(cx).can_send());
        });
        assert_eq!(session_modes.set_modes.borrow().len(), 1);
        send.send(Err(agent_client_protocol::Error::invalid_params().into()))
            .expect("mode change");
        cx.run_until_parked();
        selector.read_with(cx, |selector, cx| {
            assert!(!selector.change.read(cx).can_send());
            assert_eq!(selector.mode().0.as_ref(), "auto");
        });
        selector.update(cx, |selector, cx| selector.set_mode("manual".into(), cx));
        cx.run_until_parked();
        selector.read_with(cx, |selector, cx| {
            assert!(selector.change.read(cx).can_send());
            assert_eq!(selector.mode().0.as_ref(), "manual");
        });
        assert_eq!(
            other
                .read_with(cx, |selector, _| selector.mode())
                .0
                .as_ref(),
            "auto"
        );
    }

    #[gpui::test]
    async fn acp_legacy_mode_revocation_invalidates_a_previous_confirmation(
        cx: &mut TestAppContext,
    ) {
        use acp_thread::{AcpThreadEvent, AgentConnection as _, StubAgentConnection};
        crate::conversation_view::tests::init_test(cx);
        let project = project::Project::test(fs::FakeFs::new(cx.executor()), [], cx).await;
        let thread = cx
            .update(|cx| {
                Rc::new(StubAgentConnection::new()).new_session(
                    project,
                    util::path_list::PathList::default(),
                    cx,
                )
            })
            .await
            .expect("test session");
        let modes = Rc::new(TestSessionModes::new());
        let selector = cx.new(|cx| ModeSelector::new(modes.clone(), cx));
        selector.update(cx, |selector, cx| {
            selector
                .change
                .update(cx, |change, cx| change.bind(&thread, cx));
            selector.set_mode("manual".into(), cx);
        });
        cx.run_until_parked();
        let ready = |cx: &TestAppContext| {
            selector.read_with(cx, |selector, cx| selector.change.read(cx).can_send())
        };
        assert!(ready(cx));
        thread.update(cx, |_, cx| {
            cx.emit(AcpThreadEvent::ModeUpdated("manual".into()))
        });
        assert!(ready(cx));
        *modes.current_mode.borrow_mut() = "ask".into();
        thread.update(cx, |_, cx| {
            cx.emit(AcpThreadEvent::ModeUpdated("ask".into()))
        });
        assert!(!ready(cx));
    }

    #[gpui::test]
    fn cycling_modes_preserves_choice_order_and_wraps(cx: &mut TestAppContext) {
        let session_modes = Rc::new(TestSessionModes::new());
        let cx = cx.add_empty_window();
        let selector =
            cx.new_window_entity(|_window, cx| ModeSelector::new(session_modes.clone(), cx));

        for _ in 0..3 {
            selector.update_in(cx, |selector, window, cx| {
                selector.cycle_mode(window, cx);
            });
            cx.run_until_parked();
        }

        let expected = [
            acp::SessionConfigValueId::new("manual"),
            acp::SessionConfigValueId::new("ask"),
            acp::SessionConfigValueId::new("auto"),
        ];
        assert_eq!(session_modes.set_modes.borrow().as_slice(), &expected);
    }

    struct TestSessionModes {
        current_mode: RefCell<acp::SessionConfigValueId>,
        set_modes: RefCell<Vec<acp::SessionConfigValueId>>,
        next_response: RefCell<Option<futures::channel::oneshot::Receiver<anyhow::Result<()>>>>,
    }

    impl TestSessionModes {
        fn new() -> Self {
            Self {
                current_mode: RefCell::new(acp::SessionConfigValueId::new("auto")),
                set_modes: RefCell::new(Vec::new()),
                next_response: RefCell::default(),
            }
        }
    }

    impl AgentSessionModes for TestSessionModes {
        fn current_mode(&self) -> acp::SessionConfigValueId {
            self.current_mode.borrow().clone()
        }

        fn all_modes(&self) -> Vec<acp::SessionConfigSelectOption> {
            vec![
                acp::SessionConfigSelectOption::new("auto", "Auto"),
                acp::SessionConfigSelectOption::new("manual", "Manual"),
                acp::SessionConfigSelectOption::new("ask", "Ask"),
            ]
        }

        fn set_mode(
            &self,
            mode: acp::SessionConfigValueId,
            cx: &mut App,
        ) -> Task<anyhow::Result<()>> {
            self.set_modes.borrow_mut().push(mode.clone());
            if let Some(response) = self.next_response.borrow_mut().take() {
                return cx.spawn(async move |_| response.await?);
            }
            *self.current_mode.borrow_mut() = mode;
            Task::ready(Ok(()))
        }
    }
}
