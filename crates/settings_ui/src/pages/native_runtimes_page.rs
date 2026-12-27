use agent_servers::{
    AgentServer as _, NativeConnectionError, NativeConnectionReport, NativeIdentity,
    NativeProvider, NativeRuntimeActivity, NativeRuntimeDependencies, NativeRuntimeFailure,
    NativeRuntimeStatus, NativeSdkStatus,
};
use collections::HashMap;
use gpui::{ReadGlobal as _, Role, ScrollHandle, Subscription, Task, WeakEntity};
use project::{DisableAiSettings, Project, trusted_worktrees::TrustedWorktrees};
use settings::{Settings as _, SettingsLocation, SettingsStore};
use ui::{Tooltip, prelude::*};
use util::ResultExt as _;
use util::rel_path::RelPath;

use super::agent_catalog as catalog;
use crate::SettingsWindow;

pub(crate) fn render_native_runtimes_page(
    settings: &SettingsWindow,
    scroll: &ScrollHandle,
    window: &mut Window,
    cx: &mut Context<SettingsWindow>,
) -> AnyElement {
    let project = settings
        .active_project(cx)
        .map(|project| project.downgrade());
    let scope = project
        .as_ref()
        .map_or(cx.entity_id(), |project| project.entity_id());
    window
        .use_keyed_state::<NativeRuntimesPage>(("native-runtimes", scope), cx, |_, cx| {
            let mut page = NativeRuntimesPage {
                project,
                scroll: scroll.clone(),
                dependencies: None,
                checking: None,
                testing: None,
                reports: HashMap::default(),
                _settings: cx.observe_global::<SettingsStore>(|_, cx| cx.notify()),
                _activity: cx.observe_global::<NativeRuntimeActivity>(|page, cx| page.refresh(cx)),
            };
            page.refresh(cx);
            page
        })
        .into_any_element()
}

struct NativeRuntimesPage {
    project: Option<WeakEntity<Project>>,
    scroll: ScrollHandle,
    dependencies: Option<NativeRuntimeDependencies>,
    checking: Option<Task<()>>,
    testing: Option<(NativeProvider, Task<()>)>,
    reports: HashMap<NativeProvider, Result<NativeConnectionReport, NativeConnectionError>>,
    _activity: Subscription,
    _settings: Subscription,
}

impl NativeRuntimesPage {
    fn refresh(&mut self, cx: &mut Context<Self>) {
        self.reports.clear();
        self.testing = None;
        let project = self.project.as_ref().and_then(WeakEntity::upgrade);
        let check =
            NativeRuntimeDependencies::check(project.as_ref().map(|project| project.read(cx)), cx);
        self.checking = Some(cx.spawn(async move |this, cx| {
            let dependencies = check.await;
            this.update(cx, |page, cx| {
                page.dependencies = Some(dependencies);
                page.checking = None;
                cx.notify();
            })
            .log_err();
        }));
        cx.notify();
    }

    fn test_connection(&mut self, provider: NativeProvider, cx: &mut Context<Self>) {
        let Some(project) = self.project.as_ref().and_then(WeakEntity::upgrade) else {
            return;
        };
        if self.testing.is_some()
            || self.checking.is_some()
            || project_problem(project.read(cx), cx).is_some()
        {
            return;
        }
        self.reports.remove(&provider);
        let check = provider.test_connection(project, cx);
        self.testing = Some((
            provider,
            cx.spawn(async move |this, cx| {
                let report = check.await;
                this.update(cx, |page, cx| {
                    page.reports.insert(provider, report);
                    page.testing = None;
                    cx.notify();
                })
                .log_err();
            }),
        ));
        cx.notify();
    }

    fn claude_configuration(&self, cx: &Context<Self>) -> Div {
        let scope = if NativeProvider::claude_user_config(cx) {
            ui::t("Dedicated user settings")
        } else {
            ui::t("Isolated")
        };
        h_flex()
            .min_w_0()
            .flex_wrap()
            .justify_between()
            .gap_1()
            .child(
                Label::new(ui::t("SDK configuration"))
                    .size(LabelSize::Small)
                    .color(Color::Muted),
            )
            .child(
                div()
                    .debug_selector(|| "claude-configuration".to_owned())
                    .child(
                        Button::new("claude-configuration", scope)
                            .tab_index(0isize)
                            .size(ButtonSize::Compact)
                            .style(ButtonStyle::OutlinedGhost)
                            .tooltip(Tooltip::text(ui::t(
                                "Choose which settings new Claude chats load.",
                            )))
                            .on_click(cx.listener(|page, _, window, cx| {
                                page.choose_claude_source(window, cx)
                            })),
                    ),
            )
    }

    fn choose_claude_source(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let previous = NativeProvider::claude_user_config(cx);
        let choose = window.prompt(
            gpui::PromptLevel::Warning,
            ui::t("Choose the configuration for new Claude chats"),
            Some(ui::t("Isolated ignores user and project settings. Dedicated user settings can run hooks, plugins and MCP servers, and load rules, skills and subagents from this API profile. Only enable configurations you trust. Existing chats and Terminal keep their settings.")),
            &[
                gpui::PromptButton::cancel(ui::t("Cancel")),
                gpui::PromptButton::new(ui::t("Isolated")),
                gpui::PromptButton::new(ui::t("Dedicated user settings")),
            ],
            cx,
        );
        cx.spawn(async move |page, cx| {
            let choice = match choose.await {
                Ok(1) => false,
                Ok(2) => true,
                _ => return,
            };
            page.update(cx, |page, cx| {
                if previous != choice && previous == NativeProvider::claude_user_config(cx) {
                    settings::update_settings_file(
                        <dyn fs::Fs>::global(cx),
                        cx,
                        move |settings, _| {
                            settings
                                .agent
                                .get_or_insert_default()
                                .claude_sdk_user_config = Some(choice);
                        },
                    );
                    page.refresh(cx);
                }
            })
            .log_err();
        })
        .detach();
    }

    fn runtime(&self, provider: NativeProvider, cx: &Context<Self>) -> AnyElement {
        let selector = match provider {
            NativeProvider::Codex => "native-runtime-codex",
            NativeProvider::Claude => "native-runtime-claude",
            NativeProvider::OpenCode => "native-runtime-opencode",
        };
        let status = provider.status(cx);
        let title = provider.brand();
        let project = self.project.as_ref().and_then(WeakEntity::upgrade);
        let project_issue = match &project {
            Some(project) => project_problem(project.read(cx), cx),
            None => Some(ui::t("Open a local project to test the connection.")),
        };
        let running = self
            .testing
            .as_ref()
            .is_some_and(|(target, _)| *target == provider);
        let report = self.reports.get(&provider);
        let result = report.and_then(|result| result.as_ref().ok());
        let problem = project_issue.or_else(|| {
            self.dependencies
                .as_ref()
                .and_then(|dependencies| dependency_problem(provider, dependencies))
        });
        let state = if let Some(reason) = problem {
            Some((reason, Color::Warning))
        } else if running {
            Some((ui::t("Checking…"), Color::Info))
        } else {
            report.map(|result| match result {
                Ok(_) => (ui::t("Handshake succeeded"), Color::Success),
                Err(error) => (connection_error(*error), Color::Warning),
            })
        };
        let probe = Button::new(format!("test-{selector}"), ui::t("Test Connection"))
            .aria_label(format!("{} · {title}", ui::t("Test Connection")))
            .tab_index(0isize)
            .size(ButtonSize::Medium)
            .style(ButtonStyle::OutlinedGhost)
            .label_size(LabelSize::Small)
            .disabled(self.checking.is_some() || self.testing.is_some() || problem.is_some())
            .tooltip(Tooltip::text(problem.unwrap_or_else(|| {
                ui::t("Check the runtime and model catalog without sending a prompt.")
            })))
            .on_click(cx.listener(move |page, _, _, cx| page.test_connection(provider, cx)));
        let heading = h_flex()
            .min_w_0()
            .flex_wrap()
            .justify_between()
            .gap_2()
            .child(
                h_flex()
                    .gap_2()
                    .child(catalog::icon_tile(
                        Icon::new(provider.logo()),
                        Color::Default,
                        cx,
                    ))
                    .child(Label::new(title).weight(gpui::FontWeight::MEDIUM)),
            )
            .child(connection_badges(status, cx));
        catalog::panel(cx)
            .id(selector)
            .debug_selector(|| selector.to_owned())
            .role(Role::Group)
            .aria_label(title)
            .flex_none()
            .gap_1p5()
            .p_3()
            .child(heading)
            .when_some(self.dependencies.as_ref(), |panel, dependencies| {
                let mut details = v_flex().min_w_0().gap_1().pl_9().child(detail(
                    ui::t("Chat"),
                    ui::t(provider.label()),
                    Color::Default,
                ));
                match provider {
                    NativeProvider::Codex => {
                        if status.last_failure == Some(NativeRuntimeFailure::SignIn)
                            && result.is_none()
                        {
                            details = details.child(detail(
                                ui::t("Codex sign-in"),
                                ui::t("Sign in from a new thread"),
                                Color::Warning,
                            ));
                        }
                    }
                    NativeProvider::Claude => {
                        details = details
                            .child(sdk(ui::t("Claude Agent SDK"), dependencies.claude_sdk))
                            .child(node(cx));
                    }
                    NativeProvider::OpenCode => {
                        details = details
                            .child(sdk(ui::t("OpenCode client"), dependencies.opencode_client))
                            .child(node(cx));
                    }
                }
                let identity = result
                    .map(|result| identity_label(result.identity))
                    .unwrap_or_else(|| match provider {
                        NativeProvider::Codex => ui::t("Codex CLI · Check sign-in"),
                        NativeProvider::Claude => ui::t("ANTHROPIC_API_KEY · API billing"),
                        NativeProvider::OpenCode => ui::t("Managed by OpenCode"),
                    });
                details = details
                    .child(detail(
                        ui::t("Identity and billing"),
                        identity,
                        Color::Muted,
                    ))
                    .child(detail(
                        ui::t("Runtime version"),
                        result
                            .and_then(|report| report.version.as_deref())
                            .unwrap_or_else(|| ui::t("Not checked"))
                            .to_owned(),
                        Color::Muted,
                    ))
                    .child(detail(
                        ui::t("Default model"),
                        result
                            .and_then(|report| report.default_model.clone())
                            .unwrap_or_else(|| ui::t("Runtime default").to_owned()),
                        Color::Muted,
                    ))
                    .when_some(result, |details, report| {
                        details.child(detail(
                            ui::t("Models in catalog"),
                            report.models.to_string(),
                            Color::Muted,
                        ))
                    })
                    .child(detail(
                        ui::t("IDE tools"),
                        match result {
                            Some(report) if report.supports_project_overview => {
                                ui::t("Project overview · Approve each request in Chat")
                            }
                            _ if matches!(
                                provider,
                                NativeProvider::Claude | NativeProvider::OpenCode
                            ) =>
                            {
                                ui::t("Check support on connection")
                            }
                            None if provider == NativeProvider::Codex => {
                                ui::t("Check support on connection")
                            }
                            _ => ui::t("Project overview unavailable"),
                        },
                        Color::Muted,
                    ));
                if let Some(path) = dependencies.terminal_program(provider) {
                    let full_path = path.display().to_string();
                    details = details
                        .child(
                            h_flex()
                                .min_w_0()
                                .gap_2()
                                .justify_between()
                                .child(
                                    Label::new(ui::t("Terminal · PATH"))
                                        .size(LabelSize::Small)
                                        .color(Color::Muted),
                                )
                                .child(
                                    div()
                                        .id("agent-program")
                                        .min_w_0()
                                        .child(
                                            Label::new(full_path.clone())
                                                .size(LabelSize::Small)
                                                .truncate(),
                                        )
                                        .tooltip(Tooltip::text(full_path)),
                                ),
                        )
                        .child(detail(
                            ui::t("Terminal arguments"),
                            ui::t("None · Direct launch"),
                            Color::Muted,
                        ));
                } else {
                    details = details.child(detail(
                        ui::t("Terminal"),
                        ui::t("Not found on PATH"),
                        Color::Warning,
                    ));
                }
                if provider == NativeProvider::Claude {
                    details = details.child(self.claude_configuration(cx)).child(detail(
                        ui::t("Personal subscription"),
                        ui::t("Use Claude Code in Terminal"),
                        Color::Muted,
                    ));
                }
                panel.child(details)
            })
            .child(
                h_flex()
                    .min_w_0()
                    .pl_9()
                    .flex_wrap()
                    .justify_between()
                    .gap_2()
                    .when_some(state, |row, (message, color)| {
                        row.child(Label::new(message).size(LabelSize::Small).color(color))
                    })
                    .child(
                        div()
                            .debug_selector(move || format!("test-{selector}"))
                            .child(probe),
                    ),
            )
            .into_any_element()
    }
}

fn connection_badges(status: NativeRuntimeStatus, cx: &App) -> Div {
    let mut badges = h_flex().flex_wrap().gap_1();
    for (count, label, color) in [
        (status.connected, ui::t("Connected"), Color::Success),
        (status.connecting, ui::t("Connecting…"), Color::Info),
        (status.disconnected, ui::t("Disconnected"), Color::Warning),
    ] {
        if count > 0 {
            badges = badges.child(catalog::badge(format!("{label} · {count}"), color, cx));
        }
    }
    if status.connecting == 0
        && let Some(failure) = status.last_failure
    {
        let reason = match failure {
            NativeRuntimeFailure::SignIn => ui::t("Sign-in required"),
            NativeRuntimeFailure::Incompatible => ui::t("Incompatible"),
            NativeRuntimeFailure::Connection => ui::t("Last connection failed"),
        };
        badges = badges.child(catalog::badge(reason, Color::Warning, cx));
    }
    if status == NativeRuntimeStatus::default() {
        badges = badges.child(catalog::badge(ui::t("Not connected"), Color::Muted, cx));
    }
    badges
}

fn detail(name: &'static str, value: impl Into<SharedString>, color: Color) -> Div {
    h_flex()
        .min_w_0()
        .justify_between()
        .flex_wrap()
        .gap_x_2()
        .child(Label::new(name).size(LabelSize::Small).color(Color::Muted))
        .child(Label::new(value).size(LabelSize::Small).color(color))
}

pub(super) fn project_problem(project: &Project, cx: &App) -> Option<&'static str> {
    if !project.is_local() || project.is_shared() {
        return Some(connection_error(
            NativeConnectionError::LocalProjectRequired,
        ));
    }
    let mut trees = project.visible_worktrees(cx);
    let Some(root) = trees.next().filter(|tree| !tree.read(cx).is_single_file()) else {
        return Some(connection_error(
            NativeConnectionError::SingleFolderRequired,
        ));
    };
    if trees.next().is_some() {
        return Some(connection_error(
            NativeConnectionError::SingleFolderRequired,
        ));
    }
    let location = SettingsLocation {
        worktree_id: root.read(cx).id(),
        path: RelPath::empty(),
    };
    if DisableAiSettings::get_global(cx).disable_ai
        || DisableAiSettings::get(Some(location), cx).disable_ai
    {
        return Some(ui::t("AI is disabled for this project."));
    }
    if TrustedWorktrees::try_get_global(cx).is_none()
        || TrustedWorktrees::has_restricted_worktrees(&project.worktree_store(), cx)
    {
        return Some(connection_error(NativeConnectionError::TrustRequired));
    }
    None
}

fn dependency_problem(
    provider: NativeProvider,
    dependencies: &NativeRuntimeDependencies,
) -> Option<&'static str> {
    match provider {
        NativeProvider::Codex if !dependencies.codex_cli => {
            Some(ui::t("Install Codex CLI and add it to PATH."))
        }
        NativeProvider::Codex if !dependencies.codex_home_valid => {
            Some(ui::t("Set CODEX_HOME outside the project."))
        }
        NativeProvider::Claude if !dependencies.anthropic_key_set => {
            Some(ui::t("Set ANTHROPIC_API_KEY to use Chat."))
        }
        NativeProvider::OpenCode if !dependencies.opencode_cli => {
            Some(ui::t("Install OpenCode 2 and add it to PATH."))
        }
        NativeProvider::Claude if dependencies.claude_sdk != NativeSdkStatus::Installed => {
            Some(ui::t("Open Chat to finish SDK setup first."))
        }
        NativeProvider::OpenCode if dependencies.opencode_client != NativeSdkStatus::Installed => {
            Some(ui::t("Open Chat to finish SDK setup first."))
        }
        _ => None,
    }
}

pub(super) fn connection_error(error: NativeConnectionError) -> &'static str {
    match error {
        NativeConnectionError::LocalProjectRequired => ui::t("Open a local, unshared project."),
        NativeConnectionError::SingleFolderRequired => ui::t("Open a single project folder."),
        NativeConnectionError::Disabled => ui::t("AI is disabled for this project."),
        NativeConnectionError::TrustRequired => {
            ui::t("Trust this project before testing the connection.")
        }
        NativeConnectionError::SignInRequired => ui::t("Sign in from a new thread"),
        NativeConnectionError::Dependencies => {
            ui::t("Check the installation and refresh dependencies.")
        }
        NativeConnectionError::Connection => {
            ui::t("Handshake failed. Check the runtime version and sign-in.")
        }
        NativeConnectionError::Timeout => {
            ui::t("The connection test timed out. Retry when the runtime is available.")
        }
    }
}

fn identity_label(identity: NativeIdentity) -> &'static str {
    match identity {
        NativeIdentity::ChatGpt => ui::t("ChatGPT · Account plan"),
        NativeIdentity::CodexApiKey => ui::t("Codex API key · API billing"),
        NativeIdentity::AnthropicApiKey => ui::t("ANTHROPIC_API_KEY · API billing"),
        NativeIdentity::OpenCodeProvider => ui::t("Managed by OpenCode"),
    }
}

fn sdk(name: &'static str, status: NativeSdkStatus) -> Div {
    let (value, color) = match status {
        NativeSdkStatus::Installed => (ui::t("Installed"), Color::Success),
        NativeSdkStatus::OnDemand => (ui::t("Installs on connection"), Color::Muted),
        NativeSdkStatus::Unavailable => (ui::t("Unavailable"), Color::Warning),
    };
    detail(name, value, color)
}

fn node(cx: &App) -> Div {
    let settings = SettingsStore::global(cx).merged_settings().node.as_ref();
    let source = match settings {
        Some(settings) if settings.path.is_some() => ui::t("Custom path"),
        Some(settings) if settings.ignore_system_version == Some(true) => ui::t("Managed by Luma"),
        _ => ui::t("Automatic"),
    };
    detail(ui::t("Node.js 22+ required"), source, Color::Muted)
}

impl Render for NativeRuntimesPage {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let checking = self.checking.is_some();
        let refresh = Button::new(
            "refresh-native-runtimes",
            if checking {
                ui::t("Checking…")
            } else {
                ui::t("Refresh")
            },
        )
        .start_icon(Icon::new(IconName::RotateCw).size(IconSize::Small))
        .size(ButtonSize::Medium)
        .style(ButtonStyle::OutlinedGhost)
        .label_size(LabelSize::Small)
        .tab_index(0_isize)
        .disabled(checking)
        .tooltip(Tooltip::text(ui::t(
            "Check local dependencies without starting a runtime.",
        )))
        .on_click(cx.listener(|page, _, _, cx| page.refresh(cx)));
        v_flex()
            .id("native-runtimes-page")
            .size_full()
            .min_w_0()
            .px_8()
            .pb_16()
            .gap_3()
            .track_scroll(&self.scroll)
            .overflow_y_scroll()
            .child(
                h_flex()
                    .flex_wrap()
                    .justify_between()
                    .gap_2()
                    .child(
                        Label::new(ui::t("Connections across all Luma windows"))
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                    )
                    .child(
                        div()
                            .debug_selector(|| "refresh-native-runtimes".to_owned())
                            .child(refresh),
                    ),
            )
            .children(NativeProvider::ALL.map(|provider| self.runtime(provider, cx)))
            .child(
                Label::new(ui::t(
                    "Tests read the model catalog without sending a prompt. Manage IDE access in each Chat session.",
                ))
                .size(LabelSize::Small)
                .color(Color::Muted),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn connection_results_distinguish_identity_and_policy_boundaries() {
        assert_ne!(
            identity_label(NativeIdentity::ChatGpt),
            identity_label(NativeIdentity::CodexApiKey)
        );
        assert_ne!(
            identity_label(NativeIdentity::AnthropicApiKey),
            identity_label(NativeIdentity::OpenCodeProvider)
        );
        let errors = [
            NativeConnectionError::LocalProjectRequired,
            NativeConnectionError::SingleFolderRequired,
            NativeConnectionError::Disabled,
            NativeConnectionError::TrustRequired,
            NativeConnectionError::SignInRequired,
            NativeConnectionError::Dependencies,
            NativeConnectionError::Connection,
            NativeConnectionError::Timeout,
        ];
        let labels: std::collections::HashSet<_> =
            errors.into_iter().map(connection_error).collect();
        assert_eq!(labels.len(), errors.len());
    }
}
