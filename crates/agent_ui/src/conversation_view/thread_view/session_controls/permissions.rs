use super::*;
use agent_servers::{NativeCatalog, NativePermissionMode, NativePermissions, NativeProvider};

impl PermissionChoice {
    fn claude(mode: &str) -> Option<Self> {
        let (selector, icon, hint) = match mode {
            "default" => (
                "claude-permission-default",
                IconName::AgentHand,
                ui::t("Use Claude Code rules and ask before sensitive actions."),
            ),
            "plan" => (
                "claude-permission-plan",
                IconName::Lock,
                ui::t("Explore and plan before making changes."),
            ),
            "acceptEdits" => (
                "claude-permission-edits",
                IconName::ToolPencil,
                ui::t("Allow file edits without individual prompts."),
            ),
            "dontAsk" => (
                "claude-permission-deny",
                IconName::Lock,
                ui::t("Deny actions that would need approval."),
            ),
            "auto" => (
                "claude-permission-auto",
                IconName::AgentShield,
                ui::t("Let Claude Code review permission requests automatically."),
            ),
            _ => return None,
        };
        Some(Self {
            selector,
            title: NativeCatalog::claude_mode_label(mode),
            hint,
            icon,
            warning: matches!(mode, "acceptEdits" | "auto"),
        })
    }

    pub(super) fn codex(mode: NativePermissionMode) -> Self {
        match mode {
            NativePermissionMode::ReadOnly => Self {
                selector: "native-permission-read-only",
                title: ui::t("Read-only"),
                hint: ui::t("Ask before editing files or accessing the internet."),
                icon: IconName::Lock,
                warning: false,
            },
            NativePermissionMode::WorkspaceWrite => Self {
                selector: "native-permission-request",
                title: ui::t("Ask for approval"),
                hint: ui::t(
                    "Allow workspace edits. Ask before writing elsewhere or accessing the internet.",
                ),
                icon: IconName::AgentHand,
                warning: false,
            },
            NativePermissionMode::AutoReview => Self {
                selector: "native-permission-review",
                title: ui::t("Approve for me"),
                hint: ui::t("Allow workspace edits. Codex reviews other requests for risk."),
                icon: IconName::AgentShield,
                warning: false,
            },
            NativePermissionMode::FullAccess => Self {
                selector: "native-permission-full",
                title: ui::t("Full access"),
                hint: ui::t("Allow commands, file changes anywhere and internet access."),
                icon: IconName::AgentShieldAlert,
                warning: true,
            },
        }
    }

    fn managed(provider: NativeProvider) -> Self {
        let (title, hint) = match provider {
            NativeProvider::Claude => (
                ui::t("Managed by Claude"),
                ui::t("Claude Code has not reported any available permission modes."),
            ),
            NativeProvider::OpenCode => (
                ui::t("Managed by OpenCode"),
                ui::t("OpenCode uses its own permission rules. Review individual requests here."),
            ),
            NativeProvider::Codex => (
                ui::t("Permissions unavailable"),
                ui::t("Reopen this session to reconnect to Codex."),
            ),
        };
        Self {
            selector: "native-permission-provider",
            title,
            hint,
            icon: IconName::AgentShield,
            warning: false,
        }
    }
}

impl ThreadView {
    fn can_change_runtime_permissions(&self, thread: gpui::EntityId, cx: &Context<Self>) -> bool {
        self.thread.entity_id() == thread
            && !self.is_submitting_draft()
            && !self.has_queued_messages()
            && self.owns_composer(cx)
    }

    pub(super) fn runtime_permission_picker(
        &self,
        provider: NativeProvider,
        compact: bool,
        cx: &Context<Self>,
    ) -> PopoverMenu<ContextMenu> {
        let choice = NativePermissions::for_thread(&self.thread, cx)
            .map(|permissions| PermissionChoice::codex(permissions.selected()))
            .or_else(|| {
                if provider != NativeProvider::Claude {
                    return None;
                }
                let catalog = NativeCatalog::for_thread(&self.thread, cx)?;
                PermissionChoice::claude(catalog.claude_mode.as_deref()?)
            })
            .unwrap_or_else(|| PermissionChoice::managed(provider));
        let thread = self.thread.entity_id();
        let owner = cx.weak_entity();
        let workspace = self.workspace.clone();
        choice.picker(compact, cx).menu(move |window, cx| {
            let (permissions, claude, ready) = owner
                .update(cx, |view, cx| {
                    (
                        NativePermissions::for_thread(&view.thread, cx),
                        NativeCatalog::for_thread(&view.thread, cx)
                            .filter(|catalog| catalog.claude_modes().next().is_some()),
                        view.can_change_runtime_permissions(thread, cx),
                    )
                })
                .ok()?;
            let width = (window.viewport_size().width - px(44.)).clamp(px(180.), px(330.));
            Some(ContextMenu::build(window, cx, |menu, _, cx| {
                let mut menu = menu.custom_row(|_, cx| {
                    h_flex()
                        .py_1()
                        .child(
                            Label::new(ui::t("Permissions for this thread"))
                                .size(LabelSize::Small)
                                .color(crate::ui::control_label(
                                    cx.theme().colors().elevated_surface_background,
                                    cx,
                                )),
                        )
                        .into_any_element()
                });
                if let Some(catalog) = claude {
                    let idle = ready && catalog.can_change_claude_mode(cx);
                    menu = menu.label(if idle {
                        ui::t("Applies next turn")
                    } else {
                        ui::t("Wait for the session and queue to finish.")
                    });
                    for mode in catalog.claude_modes() {
                        let Some(choice) = PermissionChoice::claude(mode) else {
                            continue;
                        };
                        let selected = catalog.claude_mode.as_deref() == Some(mode);
                        let owner = owner.clone();
                        let catalog = catalog.clone();
                        let mode = mode.to_owned();
                        menu = menu
                            .custom_entry(
                                move |_, cx| choice.row(selected, !idle, width, cx),
                                move |_, cx| {
                                    if selected || !idle {
                                        return;
                                    }
                                    owner
                                        .update(cx, |view, cx| {
                                            if view.can_change_runtime_permissions(thread, cx)
                                                && let Err(error) =
                                                    catalog.set_claude_mode(&mode, cx)
                                            {
                                                view.handle_thread_error(error, cx);
                                            }
                                        })
                                        .log_err();
                                },
                            )
                            .selectable(idle);
                    }
                    return menu;
                }
                let Some(permissions) = permissions else {
                    let managed = PermissionChoice::managed(provider);
                    return menu
                        .custom_row(move |_, cx| managed.row(false, false, width, cx))
                        .separator()
                        .action_with_icon(
                            ui::t("Native runtimes"),
                            IconName::Settings,
                            Box::new(zed_actions::OpenSettingsAt {
                                path: "native_runtimes".into(),
                                target: None,
                            }),
                        );
                };
                let idle = ready && permissions.is_idle();
                if !idle {
                    menu = menu.label(ui::t("Wait for the session and queue to finish."));
                }
                for mode in [
                    NativePermissionMode::ReadOnly,
                    NativePermissionMode::WorkspaceWrite,
                    NativePermissionMode::AutoReview,
                    NativePermissionMode::FullAccess,
                ] {
                    let selected = permissions.selected() == mode;
                    let supported = permissions.supports(mode);
                    let disabled = !idle || !supported;
                    let mut choice = PermissionChoice::codex(mode);
                    if !supported {
                        choice.hint = ui::t("Unavailable under the current Codex configuration.");
                    }
                    let owner = owner.clone();
                    let workspace = workspace.clone();
                    let permissions = permissions.clone();
                    menu = menu
                        .custom_entry(
                            move |_, cx| choice.row(selected, disabled, width, cx),
                            move |window, cx| {
                                if selected || disabled {
                                    return;
                                }
                                let owner = owner.clone();
                                permissions
                                    .clone()
                                    .request_change(mode, window, cx, move |cx| {
                                        owner
                                            .update(cx, |view, cx| {
                                                view.can_change_runtime_permissions(thread, cx)
                                            })
                                            .unwrap_or(false)
                                    })
                                    .detach_and_notify_err(workspace.clone(), window, cx);
                            },
                        )
                        .selectable(!disabled);
                }
                menu
            }))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{AgentPanel, test_support};
    use acp_thread::StubAgentConnection;
    use gpui::{Modifiers, TestAppContext};
    use workspace::MultiWorkspace;

    #[gpui::test]
    fn claude_choices_explain_automatic_edits_and_reject_unsafe_modes(cx: &mut TestAppContext) {
        test_support::init_test(cx);
        for mode in ["default", "plan", "dontAsk", "acceptEdits", "auto"] {
            let choice = PermissionChoice::claude(mode).expect("supported mode");
            assert_eq!(choice.warning, matches!(mode, "acceptEdits" | "auto"));
            assert_eq!(choice.title, NativeCatalog::claude_mode_label(mode));
        }
        assert!(PermissionChoice::claude("bypassPermissions").is_none());
        assert!(PermissionChoice::claude("unknown").is_none());
    }

    #[gpui::test]
    async fn runtime_permission_menu_never_grants_access_by_provider_id_alone(
        cx: &mut TestAppContext,
    ) {
        test_support::init_test(cx);
        let fs = fs::FakeFs::new(cx.executor());
        cx.update(|cx| {
            ThreadMetadataStore::init_global(cx);
            ide_ai::ThreadStore::init_global(cx);
            language_model::LanguageModelRegistry::test(cx);
            <dyn fs::Fs>::set_global(fs.clone(), cx);
        });
        let project = Project::test(fs, [], cx).await;
        let (multi, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let workspace = multi.read_with(cx, |multi, _| multi.workspace().clone());
        let panel = workspace.update_in(cx, |workspace, window, cx| {
            let panel = cx.new(|cx| AgentPanel::test_new(workspace, window, cx));
            workspace.add_panel(panel.clone(), window, cx);
            workspace.set_agent_mode(true, window, cx);
            panel
        });
        for provider in NativeProvider::ALL {
            test_support::open_thread_with_custom_connection(
                &panel,
                StubAgentConnection::new().with_agent_id(provider.id()),
                cx,
            );
            let trigger = cx
                .debug_bounds("composer-permissions")
                .expect("permission button");
            cx.simulate_click(trigger.center(), Modifiers::none());
            cx.run_until_parked();
            assert!(cx.debug_bounds("native-permission-provider").is_some());
            assert!(cx.debug_bounds("native-permission-full").is_none());
            assert!(cx.debug_bounds("access-full").is_none());
            cx.simulate_keystrokes("escape");
            let view = panel.read_with(cx, |panel, cx| panel.active_thread_view(cx).expect("view"));
            view.update_in(cx, |view, window, cx| {
                let thread = view.thread.entity_id();
                assert!(view.can_change_runtime_permissions(thread, cx));
                view.add_to_queue(vec!["queued".into()], Vec::new(), window, cx);
                assert!(!view.can_change_runtime_permissions(thread, cx));
                view.message_queue = Default::default();
                view.is_loading_contents = true;
                assert!(!view.can_change_runtime_permissions(thread, cx));
                view.is_loading_contents = false;
            });
        }
    }
}
