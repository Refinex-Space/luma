use super::*;
use agent_servers::{NativeRuntimeDependencies, NativeRuntimeFailure, NativeSdkStatus};
use ui::{ContextMenuSubmenu, IconPosition};

#[derive(Clone)]
pub enum NewThreadChoice {
    NativeRuntime(NativeProvider),
    AgentTerminal(NativeProvider),
    PairedCodexTerminal,
    PairedClaudeTerminal,
    PairedOpenCodeTerminal,
    Terminal,
    External(AgentId),
    AddMoreAgents,
    Settings,
}

pub(crate) fn ai_disabled(project: &Project, cx: &App) -> bool {
    project::DisableAiSettings::get_global(cx).disable_ai
        || project.visible_worktrees(cx).any(|tree| {
            let location = settings::SettingsLocation {
                worktree_id: tree.read(cx).id(),
                path: util::rel_path::RelPath::empty(),
            };
            project::DisableAiSettings::get(Some(location), cx).disable_ai
        })
}

pub(crate) fn project_restriction(project: &Project, cx: &App) -> Option<&'static str> {
    if ai_disabled(project, cx) {
        return Some(ui::t("AI is disabled for this project."));
    }
    if !project.is_local() || project.is_shared() {
        return Some(ui::t("Open a local project outside the shared session."));
    }
    let mut trees = project.visible_worktrees(cx);
    if trees
        .next()
        .is_none_or(|tree| tree.read(cx).is_single_file())
        || trees.next().is_some()
    {
        return Some(ui::t("Open a single project folder to use this agent."));
    }
    project::trusted_worktrees::TrustedWorktrees::has_restricted_worktrees(
        &project.worktree_store(),
        cx,
    )
    .then(|| ui::t("Trust this folder before connecting an agent."))
}

pub(super) fn native_runtime_available(project: &Project, cx: &App) -> bool {
    project_restriction(project, cx).is_none()
}

fn terminal_pairing_available() -> bool {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        agent_servers::TerminalPairing::available()
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        false
    }
}

// Stable registry IDs are also accepted for manually configured connections.
// The connection itself is never rewritten, including for a colliding label.
fn acp_provider(id: &AgentId) -> Option<NativeProvider> {
    match id.as_ref() {
        agent_servers::CODEX_ID => Some(NativeProvider::Codex),
        agent_servers::CLAUDE_AGENT_ID => Some(NativeProvider::Claude),
        "opencode" => Some(NativeProvider::OpenCode),
        _ => None,
    }
}

fn ambiguous_name(name: &str) -> bool {
    let name = name.trim();
    NativeProvider::ALL.into_iter().any(|provider| {
        name.eq_ignore_ascii_case(provider.brand())
            || name.eq_ignore_ascii_case(provider.label())
            || name.eq_ignore_ascii_case(&format!("{} ACP", provider.brand()))
    })
}

pub(super) fn connection_label(id: &AgentId, name: SharedString) -> SharedString {
    if id.as_ref() == name.as_ref() {
        name
    } else {
        format!("{name} · {id}").into()
    }
}

impl NewThreadChoice {
    pub fn menu(
        menu: ContextMenu,
        workspace: &Workspace,
        source: AgentThreadSource,
        cx: &App,
        select: impl Fn(Self, &mut Window, &mut App) + Clone + 'static,
    ) -> ContextMenu {
        Self::choices(menu, workspace, Some(source), cx, select)
    }

    pub(super) fn choices(
        mut menu: ContextMenu,
        workspace: &Workspace,
        source: Option<AgentThreadSource>,
        cx: &App,
        select: impl Fn(Self, &mut Window, &mut App) + Clone + 'static,
    ) -> ContextMenu {
        let panel = workspace.panel::<AgentPanel>(cx);
        let revision = panel
            .as_ref()
            .map(|panel| (panel.downgrade(), panel.read(cx).directory_generation));
        let select = move |choice: Self, window: &mut Window, cx: &mut App| {
            if let Some((panel, generation)) = &revision {
                let Some(panel) = panel.upgrade() else { return };
                let panel = panel.read(cx);
                if panel.directory_generation != *generation
                    && !matches!(
                        choice,
                        Self::Settings | Self::AddMoreAgents | Self::Terminal
                    )
                {
                    let workspace = panel.workspace.clone();
                    AgentPanel::show_deferred_toast(
                        &workspace,
                        ui::t("The selected project or agent is no longer available."),
                        cx,
                    );
                    return;
                }
            }
            select(choice, window, cx);
        };
        let handler = |choice: Self| {
            let select = select.clone();
            move |window: &mut Window, cx: &mut App| select(choice.clone(), window, cx)
        };
        let panel = panel.as_ref().map(|panel| panel.read(cx));
        let toolbar = panel.filter(|_| source == Some(AgentThreadSource::AgentPanel));
        if let Some(panel) = toolbar {
            menu = menu.context(panel.focus_handle(cx));
        }
        let project = workspace.project().read(cx);
        let store = project.agent_server_store().read(cx);
        let restriction = project_restriction(project, cx);
        let dependencies = panel.and_then(|panel| panel.runtime_dependencies.as_ref());
        let from_terminal =
            source.is_some() && panel.is_some_and(|panel| panel.active_terminal_id().is_some());
        for provider in NativeProvider::ALL {
            let status = agent_status(provider, restriction, dependencies, cx);
            let terminal_available =
                dependencies.is_some_and(|check| check.terminal_program(provider).is_some());
            let prefer_terminal = source.is_some()
                && panel.is_some_and(|panel| panel.terminal_preferences.contains(&provider));
            let advanced = store
                .external_agents()
                .filter(|id| acp_provider(id) == Some(provider))
                .cloned()
                .collect::<Vec<_>>();
            let select = select.clone();
            let shared = project.is_via_collab() || ai_disabled(project, cx);
            let label = provider.brand();
            let personal_subscription = provider == NativeProvider::Claude
                && dependencies.is_some_and(|check| !check.anthropic_key_set);
            menu = menu.item(
                ContextMenuSubmenu::new(label, move |mut menu, _, _| {
                    let choose = |choice: Self| {
                        let select = select.clone();
                        move |window: &mut Window, cx: &mut App| select(choice.clone(), window, cx)
                    };
                    if let Some(reason) = restriction {
                        menu = menu.header(reason);
                    }
                    menu = menu.item(
                        ContextMenuEntry::new(if from_terminal {
                            ui::t("New chat session")
                        } else {
                            ui::t("Chat")
                        })
                        .icon(IconName::Chat)
                        .toggle(IconPosition::End, !prefer_terminal)
                        .disabled(restriction.is_some())
                        .handler(choose(Self::NativeRuntime(provider))),
                    );
                    if source.is_some() {
                        if personal_subscription {
                            menu = menu.label(ui::t("Personal subscription? Use Terminal."));
                        }
                        menu = menu.item(
                            ContextMenuEntry::new(ui::t("New terminal session"))
                                .icon(IconName::Terminal)
                                .toggle(IconPosition::End, prefer_terminal)
                                .disabled(restriction.is_some())
                                .handler(choose(Self::AgentTerminal(provider))),
                        );
                        if terminal_available && terminal_pairing_available() {
                            menu = menu.item(
                                ContextMenuEntry::new(ui::t("New terminal with IDE pairing"))
                                    .icon(IconName::Terminal)
                                    .disabled(restriction.is_some())
                                    .handler(choose(match provider {
                                        NativeProvider::Codex => Self::PairedCodexTerminal,
                                        NativeProvider::Claude => Self::PairedClaudeTerminal,
                                        NativeProvider::OpenCode => Self::PairedOpenCodeTerminal,
                                    })),
                            );
                        } else if terminal_available {
                            menu = menu.label(ui::t("IDE pairing is unavailable on this system."));
                        } else {
                            menu = menu.label(ui::t("Install the CLI to use Terminal."));
                        }
                    }
                    if !advanced.is_empty() {
                        menu = menu.separator().header(ui::t("Advanced connections"));
                        for id in &advanced {
                            menu = menu.item(
                                ContextMenuEntry::new(format!("ACP · {id}"))
                                    .icon(IconName::Sparkle)
                                    .disabled(shared)
                                    .handler(choose(Self::External(id.clone()))),
                            );
                        }
                    }
                    if source.is_some() {
                        menu = menu.separator().item(
                            ContextMenuEntry::new(ui::t("Settings"))
                                .icon(IconName::Settings)
                                .handler(choose(Self::Settings)),
                        );
                    }
                    menu
                })
                .id(provider.id().0)
                .custom_trigger(move |_, _| {
                    h_flex()
                        .debug_selector(move || format!("MENU_ITEM-{label}"))
                        .w_full()
                        .gap_2()
                        .child(
                            Icon::new(provider.logo())
                                .size(IconSize::Small)
                                .color(Color::Muted),
                        )
                        .child(Label::new(label))
                        .child(div().flex_1())
                        .child(Label::new(status).size(LabelSize::Small).alpha(0.8))
                        .child(
                            Icon::new(IconName::ChevronRight)
                                .size(IconSize::Small)
                                .color(Color::Muted),
                        )
                        .into_any_element()
                }),
            );
        }

        let registry = project::AgentRegistryStore::try_global(cx);
        let registry = registry.as_ref().map(|registry| registry.read(cx));
        let agents = store
            .external_agents()
            .filter(|id| acp_provider(id).is_none())
            .map(|id| {
                let registered = registry.and_then(|registry| registry.agent(id));
                let name = store
                    .agent_display_name(id)
                    .or_else(|| registered.map(|agent| agent.name().clone()))
                    .unwrap_or_else(|| id.0.clone());
                let icon = store
                    .agent_icon(id)
                    .or_else(|| registered.and_then(|agent| agent.icon_path().cloned()));
                (id, name, icon)
            })
            .sorted_unstable_by_key(|(id, name, _)| (name.trim().to_lowercase(), id.0.clone()));
        if agents.len() > 0 {
            menu = menu.separator();
        }
        let mut custom = Vec::new();
        let names = agents
            .clone()
            .map(|(_, name, _)| name.trim().to_lowercase())
            .counts();
        for (id, name, icon) in agents {
            if NativeProvider::from_id(id).is_some() || *id == *ide_ai::LEGACY_AGENT_ID {
                menu = menu.item(
                    ContextMenuEntry::new(
                        ui::t("Reserved agent ID · {id}").replace("{id}", id.as_ref()),
                    )
                    .disabled(true),
                );
                continue;
            }
            if ambiguous_name(&name) {
                custom.push((id.clone(), name));
                continue;
            }
            let duplicate = names
                .get(&name.trim().to_lowercase())
                .is_some_and(|count| *count > 1);
            let label = if duplicate {
                connection_label(id, name)
            } else {
                Agent::external_label(name)
            };
            let disabled = project.is_via_collab() || ai_disabled(project, cx);
            let key = Agent::Custom { id: id.clone() };
            let entry = panel
                .and_then(|panel| panel.connection_store().read(cx).entry(&key))
                .map(|entry| entry.read(cx));
            use crate::agent_connection_store::AgentConnectionEntry;
            let status = match entry {
                _ if disabled => ui::t("Project restricted"),
                Some(AgentConnectionEntry::Connecting { .. }) => ui::t("Connecting…"),
                Some(AgentConnectionEntry::Connected(state)) => {
                    if state.connection.auth_status().is_some_and(|mut status| {
                        status.borrow().as_ref().is_some_and(|snapshot| {
                            snapshot.state == acp_v2::AuthState::Unauthenticated
                        })
                    }) {
                        ui::t("Sign in required")
                    } else {
                        ui::t("Connected")
                    }
                }
                Some(AgentConnectionEntry::Error { .. }) => ui::t("Connection failed"),
                None => ui::t("Configured"),
            };
            let select = handler(Self::External(id.clone()));
            menu = menu
                .custom_entry(
                    move |_, _| {
                        let selector = label.clone();
                        h_flex()
                            .w_full()
                            .min_w_0()
                            .gap_2()
                            .debug_selector(move || format!("MENU_ITEM-{selector}"))
                            .child(
                                icon.clone()
                                    .map(Icon::from_external_svg)
                                    .unwrap_or_else(|| Icon::new(IconName::Sparkle))
                                    .size(IconSize::Small)
                                    .color(Color::Muted),
                            )
                            .child(
                                div()
                                    .min_w_0()
                                    .flex_1()
                                    .child(Label::new(label.clone()).truncate()),
                            )
                            .child(
                                Label::new(status)
                                    .size(LabelSize::Small)
                                    .color(Color::Muted),
                            )
                            .into_any_element()
                    },
                    move |window, cx| {
                        if !disabled {
                            select(window, cx)
                        }
                    },
                )
                .selectable(!disabled);
        }
        if !custom.is_empty() {
            let select = select.clone();
            let shared = project.is_via_collab() || ai_disabled(project, cx);
            menu = menu.submenu_with_icon(
                ui::t("Custom connections"),
                IconName::Sparkle,
                move |mut menu, _, _| {
                    for (id, name) in &custom {
                        let label = connection_label(id, name.clone());
                        let id = id.clone();
                        let select = select.clone();
                        menu = menu.item(ContextMenuEntry::new(label).disabled(shared).handler(
                            move |window, cx| select(Self::External(id.clone()), window, cx),
                        ));
                    }
                    menu
                },
            );
        }
        if source.is_none() {
            return menu;
        }
        menu = menu.separator().item(
            ContextMenuEntry::new(ui::t("Add More Agents"))
                .icon(IconName::Plus)
                .icon_color(Color::Muted)
                .handler(handler(Self::AddMoreAgents)),
        );
        if panel.is_some_and(|panel| panel.supports_terminal(cx)) {
            menu = menu.separator().item(
                ContextMenuEntry::new(ui::t("Terminal"))
                    .when(toolbar.is_some(), |entry| {
                        entry.action(Box::new(NewTerminalThread))
                    })
                    .icon(IconName::Terminal)
                    .icon_color(Color::Muted)
                    .handler(handler(Self::Terminal)),
            );
        }
        menu
    }

    pub fn available_in(&self, workspace: &Workspace, cx: &App) -> bool {
        let Some(panel) = workspace.panel::<AgentPanel>(cx) else {
            return false;
        };
        let panel = panel.read(cx);
        if !panel.has_open_project(cx) {
            return false;
        }
        let project = workspace.project().read(cx);
        match self {
            Self::AddMoreAgents | Self::Settings => true,
            Self::PairedCodexTerminal
            | Self::PairedClaudeTerminal
            | Self::PairedOpenCodeTerminal => {
                terminal_pairing_available() && native_runtime_available(project, cx)
            }
            Self::NativeRuntime(_) | Self::AgentTerminal(_) => {
                native_runtime_available(project, cx)
            }
            Self::Terminal => panel.supports_terminal(cx),
            Self::External(id) => Agent::Custom { id: id.clone() }
                .unavailable_reason(project, cx)
                .is_none(),
        }
    }

    pub fn open(
        self,
        workspace: &mut Workspace,
        source: AgentThreadSource,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) {
        if !self.available_in(workspace, cx) {
            AgentPanel::show_deferred_toast(
                &workspace.weak_handle(),
                ui::t("The selected project or agent is no longer available."),
                cx,
            );
            return;
        }
        if matches!(self, Self::AddMoreAgents) {
            crate::open_agent_registry(workspace, &zed_actions::AcpRegistry, window, cx);
            return;
        }
        if let Some(panel) = workspace.panel::<AgentPanel>(cx) {
            panel.update(cx, |panel, cx| match self {
                Self::NativeRuntime(provider) => {
                    panel.choose_chat(Agent::NativeRuntime(provider), source, window, cx)
                }
                Self::External(id) => panel.choose_chat(Agent::Custom { id }, source, window, cx),
                Self::PairedCodexTerminal => {
                    panel.start_agent_terminal(NativeProvider::Codex, true, source, window, cx)
                }
                Self::PairedOpenCodeTerminal => {
                    panel.start_agent_terminal(NativeProvider::OpenCode, true, source, window, cx)
                }
                Self::PairedClaudeTerminal => {
                    panel.start_agent_terminal(NativeProvider::Claude, true, source, window, cx)
                }
                Self::AgentTerminal(provider) => {
                    panel.new_agent_terminal(provider, source, window, cx)
                }
                Self::Terminal => panel.new_terminal(Some(workspace), source, window, cx),
                Self::Settings => panel.open_configuration(window, cx),
                Self::AddMoreAgents => {}
            });
            if source == AgentThreadSource::Sidebar {
                workspace.focus_panel::<AgentPanel>(window, cx);
            }
        }
    }
}

pub(super) fn codex_ready(panel: &AgentPanel, cx: &App) -> bool {
    let status = NativeProvider::Codex.status(cx);
    native_runtime_available(panel.project.read(cx), cx)
        && (status.connected > 0
            || (status.last_failure.is_none()
                && panel
                    .runtime_dependencies
                    .as_ref()
                    .is_some_and(|check| check.codex_cli && check.codex_home_valid)))
}

fn agent_status(
    provider: NativeProvider,
    restriction: Option<&str>,
    check: Option<&NativeRuntimeDependencies>,
    cx: &App,
) -> &'static str {
    if restriction.is_some() {
        return ui::t("Project restricted");
    }
    let status = provider.status(cx);
    if status.connected > 0 {
        return ui::t("Connected");
    }
    if let Some(error) = status.last_failure {
        return match error {
            NativeRuntimeFailure::SignIn => ui::t("Sign in required"),
            NativeRuntimeFailure::Incompatible => ui::t("Incompatible"),
            NativeRuntimeFailure::Connection => ui::t("Connection failed"),
        };
    }
    let Some(check) = check else {
        return ui::t("Checking…");
    };
    match provider {
        NativeProvider::Codex if !check.codex_cli => ui::t("Install required"),
        NativeProvider::Codex if !check.codex_home_valid => ui::t("Check settings"),
        NativeProvider::Claude if !check.anthropic_key_set => ui::t("API key required"),
        NativeProvider::Claude if check.claude_sdk != NativeSdkStatus::Installed => {
            ui::t("Install required")
        }
        NativeProvider::OpenCode
            if !check.opencode_cli || check.opencode_client != NativeSdkStatus::Installed =>
        {
            ui::t("Install required")
        }
        _ => ui::t("Ready"),
    }
}

impl AgentPanel {
    pub(super) fn check_dependencies(&mut self, cx: &mut Context<Self>) {
        self.runtime_dependencies = None;
        let task = NativeRuntimeDependencies::check(Some(self.project.read(cx)), cx);
        self.dependency_check = cx.spawn(async move |this, cx| {
            let check = task.await;
            this.update(cx, |this, cx| {
                this.runtime_dependencies = Some(check);
                cx.notify();
            })
            .log_err();
        });
    }

    pub(super) fn choose_chat(
        &mut self,
        agent: Agent,
        source: AgentThreadSource,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let replaced_default = self.selected_agent.is_legacy_history();
        let migration = self.active_conversation_view().and_then(|view| {
            let view = view.read(cx);
            if view.agent_key() == &agent
                || view
                    .agent_key()
                    .unavailable_reason(self.project.read(cx), cx)
                    .is_none()
                || !view.has_local_draft(cx)
            {
                return None;
            }
            let blocks = crate::message_editor::MessageEditor::without_editor_context(
                &view
                    .local_draft_editor()?
                    .read(cx)
                    .draft_content_blocks_snapshot(cx),
            );
            let text = blocks
                .iter()
                .filter_map(|block| match block {
                    acp_v2::ContentBlock::Text(text) if visible_handoff_text(text) => {
                        Some(text.text.as_str())
                    }
                    _ => None,
                })
                .join("");
            (!text.trim().is_empty()).then_some(text)
        });
        if let Some(text) = &migration {
            if text.len() > HANDOFF_TEXT_LIMIT {
                Self::show_deferred_toast(
                    &self.workspace,
                    ui::t("This draft is too large to hand off. Shorten it to 16 KiB or less."),
                    cx,
                );
                return;
            }
            if let Err(error) = crate::message_editor::context::check_text(text) {
                Self::show_deferred_toast(&self.workspace, error.to_string(), cx);
                return;
            }
        }
        self.pending_terminal_spawn = None;
        if let Agent::NativeRuntime(provider) = agent {
            self.terminal_preferences.remove(&provider);
        }
        self.set_selected_agent_and_persist(agent.clone(), cx);
        self.serialize(cx);
        if let Some(text) = migration {
            self.external_thread(
                Some(agent),
                None,
                None,
                None,
                Some(AgentInitialContent::ContentBlock {
                    blocks: vec![acp_v2::ContentBlock::Text(acp_v2::TextContent::new(text))],
                    auto_submit: false,
                }),
                true,
                AgentThreadSource::Handoff,
                window,
                cx,
            );
            return;
        }
        if replaced_default {
            // Changing the saved choice alone never starts a provider process.
            self.activate_new_chat(true, AgentThreadSource::Handoff, window, cx);
            return;
        }
        let native = matches!(agent, Agent::NativeRuntime(_));
        if native
            && let Some(view) = self.active_conversation_view().cloned()
            && view.read(cx).agent_key() == &agent
            && view.read(cx).local_draft_editor().is_some()
        {
            view.update(cx, |view, cx| view.connect_local_draft(window, cx));
            return;
        }
        self.activate_new_chat(
            true,
            if native {
                AgentThreadSource::AgentPanel
            } else {
                source
            },
            window,
            cx,
        );
        if native
            && let Some(view) = self.active_conversation_view().cloned()
            && view.read(cx).agent_key() == &agent
            && view.read(cx).local_draft_editor().is_some()
        {
            view.update(cx, |view, cx| view.connect_local_draft(window, cx));
        }
    }
}
