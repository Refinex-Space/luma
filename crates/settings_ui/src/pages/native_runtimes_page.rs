use agent_servers::{
    AgentServer as _, NativeProvider, NativeRuntimeActivity, NativeRuntimeDependencies,
    NativeRuntimeFailure, NativeRuntimeStatus, NativeSdkStatus,
};
use gpui::{ReadGlobal as _, Role, ScrollHandle, Subscription, Task, WeakEntity};
use project::Project;
use settings::SettingsStore;
use ui::{Tooltip, prelude::*};
use util::ResultExt as _;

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
    _activity: Subscription,
}

impl NativeRuntimesPage {
    fn refresh(&mut self, cx: &mut Context<Self>) {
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

    fn runtime(&self, provider: NativeProvider, cx: &App) -> impl IntoElement {
        let selector = match provider {
            NativeProvider::Codex => "native-runtime-codex",
            NativeProvider::Claude => "native-runtime-claude",
            NativeProvider::OpenCode => "native-runtime-opencode",
        };
        let status = provider.status(cx);
        let title = ui::t(provider.label());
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
                let details = v_flex().min_w_0().gap_1().pl_9();
                let details = match provider {
                    NativeProvider::Codex => details
                        .child(cli(ui::t("Codex CLI"), dependencies.codex_cli))
                        .when(!dependencies.codex_home_valid, |details| {
                            details.child(detail(
                                ui::t("CODEX_HOME"),
                                ui::t("Invalid location"),
                                Color::Warning,
                            ))
                        })
                        .child(detail(
                            ui::t("ChatGPT sign-in"),
                            if status.last_failure == Some(NativeRuntimeFailure::SignIn) {
                                ui::t("Sign in from a new thread")
                            } else if status.connected > 0 {
                                ui::t("Verified by Codex")
                            } else {
                                ui::t("Checked on connection")
                            },
                            Color::Muted,
                        )),
                    NativeProvider::Claude => details
                        .child(if dependencies.anthropic_key_set {
                            detail(
                                ui::t("ANTHROPIC_API_KEY"),
                                ui::t("Set in environment"),
                                Color::Success,
                            )
                        } else {
                            detail(ui::t("ANTHROPIC_API_KEY"), ui::t("Not set"), Color::Warning)
                        })
                        .child(sdk(ui::t("Claude Agent SDK"), dependencies.claude_sdk))
                        .child(node(cx)),
                    NativeProvider::OpenCode => details
                        .child(cli(
                            ui::t("OpenCode CLI (2.x required)"),
                            dependencies.opencode_cli,
                        ))
                        .child(sdk(ui::t("OpenCode client"), dependencies.opencode_client))
                        .child(node(cx))
                        .child(detail(
                            ui::t("Provider credentials"),
                            ui::t("Managed by OpenCode"),
                            Color::Muted,
                        )),
                };
                panel.child(details)
            })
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
            NativeRuntimeFailure::Connection => ui::t("Last connection failed"),
        };
        badges = badges.child(catalog::badge(reason, Color::Warning, cx));
    }
    if status == NativeRuntimeStatus::default() {
        badges = badges.child(catalog::badge(ui::t("Not connected"), Color::Muted, cx));
    }
    badges
}

fn detail(name: &'static str, value: &'static str, color: Color) -> Div {
    h_flex()
        .min_w_0()
        .justify_between()
        .flex_wrap()
        .gap_x_2()
        .child(Label::new(name).size(LabelSize::Small).color(Color::Muted))
        .child(Label::new(value).size(LabelSize::Small).color(color))
}

fn cli(name: &'static str, available: bool) -> Div {
    if available {
        detail(name, ui::t("Found on PATH"), Color::Success)
    } else {
        detail(name, ui::t("Not found on PATH"), Color::Warning)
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
                    "Start a thread in a trusted local folder to connect.",
                ))
                .size(LabelSize::Small)
                .color(Color::Muted),
            )
    }
}
