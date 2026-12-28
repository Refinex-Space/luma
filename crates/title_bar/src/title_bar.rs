mod application_menu;
pub mod collab;
mod github;
mod onboarding_banner;
mod update_version;
mod workbench;

use crate::application_menu::{ApplicationMenu, show_menus};

use agent_settings::AgentSettings;
use arrayvec::ArrayVec;
use git_ui_core::worktree_picker::WorktreePicker;
use path::PathStyle;
pub use platform_title_bar::{
    self, DraggedWindowTab, MergeAllWindows, MoveTabToNewWindow, PlatformTitleBar,
    ShowNextWindowTab, ShowPreviousWindowTab,
};
use platform_title_bar::{SystemWindowTabs, TitleBarSettings};
use project::{
    WorktreePaths, delta_checkout_short_name, linked_worktree_short_name, repo_identity_path,
};

#[cfg(not(target_os = "macos"))]
use crate::application_menu::{
    ActivateDirection, ActivateMenuLeft, ActivateMenuRight, OpenApplicationMenu,
};

use auto_update::AutoUpdateStatus;
use call::ActiveCall;
use client::{Client, UserStore};
use command_palette_hooks::CommandPaletteFilter;

use gpui::{
    Anchor, AnyElement, AnyView, App, Context, Element, Entity, Focusable, InteractiveElement,
    IntoElement, MouseButton, ParentElement, Render, StatefulInteractiveElement, Styled,
    Subscription, TaskExt, WeakEntity, Window, actions, div,
};
use onboarding_banner::OnboardingBanner;
use project::{
    Project, git_store::GitStoreEvent, project_settings::ProjectSettings,
    trusted_worktrees::TrustedWorktrees,
};
use remote::RemoteConnectionOptions;
use settings::{Settings as _, SettingsStore};

use std::any::TypeId;
use std::path::Path;
use std::sync::Arc;
use theme::ActiveTheme;
use ui::{
    ButtonLike, ContextMenu, IconWithIndicator, Indicator, PopoverMenu, PopoverMenuHandle,
    TintColor, Tooltip, prelude::*, utils::platform_title_bar_height,
};
use update_version::UpdateVersion;
use util::ResultExt;
use workspace::{AccessibleMode, MultiWorkspace, ToggleWorktreeSecurity, Workspace};

use zed_actions::OpenRemote;

pub use onboarding_banner::restore_banner;

const MAX_PROJECT_NAME_LENGTH: usize = 40;
const MAX_BRANCH_NAME_LENGTH: usize = 40;
const MAX_SHORT_SHA_LENGTH: usize = 8;

actions!(
    collab,
    [
        /// A debug action to simulate an update being available to test the update banner UI.
        SimulateUpdateAvailable
    ]
);

actions!(
    workspace,
    [
        /// Switches to the classic, editor-focused panel layout.
        UseClassicLayout,
        /// Switches to the agentic panel layout.
        UseAgenticLayout,
    ]
);

pub fn init(cx: &mut App) {
    platform_title_bar::PlatformTitleBar::init(cx);

    update_layout_action_filter(cx);

    cx.observe_global::<SettingsStore>(update_layout_action_filter)
        .detach();

    cx.observe_new(|workspace: &mut Workspace, window, cx| {
        let Some(window) = window else {
            return;
        };
        let window_tabs = cx.new(|_| SystemWindowTabs::new());
        workspace.set_window_tabs_item(AnyView::from(window_tabs), cx);
        apply_title_bar_visibility(workspace, window, cx);

        cx.observe_global_in::<SettingsStore>(window, apply_title_bar_visibility)
            .detach();
        cx.observe_window_bounds(window, apply_title_bar_visibility)
            .detach();

        workspace.register_action(|workspace, _: &UseClassicLayout, window, cx| {
            workspace.set_agent_mode(false, window, cx);
        });

        workspace.register_action(|workspace, _: &UseAgenticLayout, window, cx| {
            workspace.set_agent_mode(true, window, cx);
        });

        workspace.register_action(|workspace, _: &SimulateUpdateAvailable, _window, cx| {
            if let Some(titlebar) = workspace
                .titlebar_item()
                .and_then(|item| item.downcast::<TitleBar>().ok())
            {
                titlebar.update(cx, |titlebar, cx| {
                    titlebar.toggle_update_simulation(cx);
                });
            }
        });

        #[cfg(not(target_os = "macos"))]
        workspace.register_action(|workspace, action: &OpenApplicationMenu, window, cx| {
            if let Some(titlebar) = workspace
                .titlebar_item()
                .and_then(|item| item.downcast::<TitleBar>().ok())
            {
                titlebar.update(cx, |titlebar, cx| {
                    if let Some(ref menu) = titlebar.application_menu {
                        menu.update(cx, |menu, cx| menu.open_menu(action, window, cx));
                    }
                });
            }
        });

        #[cfg(not(target_os = "macos"))]
        workspace.register_action(|workspace, _: &ActivateMenuRight, window, cx| {
            if let Some(titlebar) = workspace
                .titlebar_item()
                .and_then(|item| item.downcast::<TitleBar>().ok())
            {
                titlebar.update(cx, |titlebar, cx| {
                    if let Some(ref menu) = titlebar.application_menu {
                        menu.update(cx, |menu, cx| {
                            menu.navigate_menus_in_direction(ActivateDirection::Right, window, cx)
                        });
                    }
                });
            }
        });

        #[cfg(not(target_os = "macos"))]
        workspace.register_action(|workspace, _: &ActivateMenuLeft, window, cx| {
            if let Some(titlebar) = workspace
                .titlebar_item()
                .and_then(|item| item.downcast::<TitleBar>().ok())
            {
                titlebar.update(cx, |titlebar, cx| {
                    if let Some(ref menu) = titlebar.application_menu {
                        menu.update(cx, |menu, cx| {
                            menu.navigate_menus_in_direction(ActivateDirection::Left, window, cx)
                        });
                    }
                });
            }
        });
    })
    .detach();
}

fn apply_title_bar_visibility(
    workspace: &mut Workspace,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let visible = TitleBarSettings::is_title_bar_visible(window, cx);

    if !visible {
        workspace.clear_titlebar_item(window, cx);
    } else if workspace.titlebar_item().is_none() {
        let multi_workspace = workspace.multi_workspace().cloned();
        let item = cx.new(|cx| TitleBar::new("title-bar", workspace, multi_workspace, window, cx));
        workspace.set_titlebar_item(AnyView::from(item), window, cx);
    }

    #[cfg(target_os = "macos")]
    window.set_native_titlebar_visibility(visible);
}

/// Hides or shows the panel layout actions in the command palette based on
/// whether AI is currently disabled.
fn update_layout_action_filter(cx: &mut App) {
    let enabled = AgentSettings::get_global(cx).enabled(cx);
    let layout_actions = [
        TypeId::of::<UseClassicLayout>(),
        TypeId::of::<UseAgenticLayout>(),
    ];
    CommandPaletteFilter::update_global(cx, |filter, _| {
        if enabled {
            filter.show_action_types(layout_actions.iter());
        } else {
            filter.hide_action_types(&layout_actions);
        }
    });
}

pub struct TitleBar {
    platform_titlebar: Entity<PlatformTitleBar>,
    project: Entity<Project>,
    user_store: Entity<UserStore>,
    github: Entity<github::GitHub>,
    client: Arc<Client>,
    workspace: WeakEntity<Workspace>,
    multi_workspace: Option<WeakEntity<MultiWorkspace>>,
    application_menu: Option<Entity<ApplicationMenu>>,
    _subscriptions: Vec<Subscription>,
    banner: Option<Entity<OnboardingBanner>>,
    update_version: Entity<UpdateVersion>,
    screen_share_popover_handle: PopoverMenuHandle<ContextMenu>,
    _diagnostics_subscription: Option<gpui::Subscription>,
}

impl Render for TitleBar {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.multi_workspace.is_none() {
            if let Some(mw) = self
                .workspace
                .upgrade()
                .and_then(|ws| ws.read(cx).multi_workspace().cloned())
            {
                self.multi_workspace = Some(mw.clone());
                self.platform_titlebar.update(cx, |titlebar, _cx| {
                    titlebar.set_multi_workspace(mw);
                });
            }
        }

        let title_bar_settings = *TitleBarSettings::get_global(cx);
        let button_layout = title_bar_settings.button_layout;
        let is_git_enabled = ProjectSettings::get_global(cx).git.enabled.status;

        let show_menus = show_menus(cx);

        let mut children = <ArrayVec<_, 2>>::new();
        let width = workbench::TitleBarWidth::for_window(self, window, cx);
        let workspace = self.workspace.upgrade();
        let workspace = workspace.as_ref().map(|workspace| workspace.read(cx));
        let agent_mode = workspace.is_some_and(Workspace::is_agent_mode);
        let navigation_open =
            workspace.is_some_and(|workspace| workspace.agent_navigation_visible(window));
        let editor_open = workspace.is_some_and(Workspace::agent_editor_open);
        let has_project_gradient = workspace.is_some_and(Workspace::has_project_gradient);
        let mut project_name = None;
        let mut repository = None;
        let mut linked_worktree_name = None;
        if let Some(worktree) = self.effective_active_worktree(cx) {
            let path_style = worktree.read(cx).path_style();
            repository = self.get_repository_for_worktree(&worktree, path_style, cx);
            let worktree_abs_path = worktree.read(cx).abs_path();
            project_name = worktree
                .read(cx)
                .root_name()
                .file_name()
                .map(SharedString::from);
            if let Some(repo) = &repository {
                let repo = repo.read(cx);
                let worktree_paths = self.project.read(cx).worktree_paths(cx);
                let delta_checkout =
                    delta_checkout_identity(&worktree_paths, &worktree_abs_path, path_style);
                let identity = match &delta_checkout {
                    Some((source_path, _)) => source_path,
                    None => repo_identity_path(&repo.common_dir_abs_path, path_style),
                };
                linked_worktree_name = delta_checkout
                    .as_ref()
                    .map(|(_, worktree_name)| worktree_name.clone())
                    .or_else(|| {
                        linked_worktree_short_name(
                            repo.linked_worktree_anchor_path(),
                            repo.work_directory_abs_path.as_ref(),
                            path_style,
                        )
                    })
                    .or_else(|| {
                        repo.is_linked_worktree()
                            .then_some(project_name.clone())
                            .flatten()
                    });

                let display_name =
                    if path_style.extension(identity) == Some(std::ffi::OsStr::new("git")) {
                        path_style.file_stem(identity)
                    } else {
                        path_style.file_name(identity)
                    };

                if let Some(repo_name) = display_name.and_then(|n| n.to_str()) {
                    let visible_worktrees_in_repo =
                        self.visible_worktrees_in_repository(repo, path_style, cx);
                    let name = if visible_worktrees_in_repo == 1 {
                        if let Ok(relative) = path_style
                            .strip_prefix(&worktree_abs_path, &*repo.work_directory_abs_path)
                        {
                            if relative.as_os_str().is_empty() {
                                repo_name.to_string()
                            } else {
                                format!(
                                    "{}{}{}",
                                    repo_name,
                                    path_style.primary_separator(),
                                    relative.display()
                                )
                            }
                        } else {
                            repo_name.to_string()
                        }
                    } else {
                        repo_name.to_string()
                    };
                    project_name = Some(SharedString::from(name));
                }
            }
        }

        let project_controls = h_flex()
            .id("project-controls")
            .h_full()
            .min_w_0()
            .overflow_x_scroll()
            .gap_0p5()
            .map(|title_bar| {
                let mut render_project_items =
                    title_bar_settings.show_branch_name || title_bar_settings.show_project_items;
                title_bar
                    .when_some(
                        self.application_menu.clone().filter(|_| !show_menus),
                        |title_bar, menu| {
                            // Hide the project/branch items to make room when the
                            // menu bar is expanded -- except in accessible mode,
                            // where the menu bar is always expanded but those
                            // controls must still remain reachable.
                            render_project_items &= !menu
                                .update(cx, |menu, cx| menu.all_menus_shown(cx))
                                || cx.accessible_mode();
                            title_bar.child(menu)
                        },
                    )
                    .children(self.render_restricted_mode(cx))
                    .when(render_project_items, |title_bar| {
                        title_bar
                            .when(title_bar_settings.show_project_items, |title_bar| {
                                let title = self.render_project_name(project_name, window, cx);
                                let title = if has_project_gradient {
                                    let workspace = self.workspace.clone();
                                    div()
                                        .min_w_0()
                                        .child(title)
                                        .on_children_prepainted(move |bounds, _, cx| {
                                            if let Some(workspace) = workspace.upgrade()
                                                && let Some(title) = bounds.first()
                                            {
                                                workspace
                                                    .read(cx)
                                                    .set_project_title_center(title.center().x);
                                            }
                                        })
                                        .into_any_element()
                                } else {
                                    title.into_any_element()
                                };
                                title_bar
                                    .children(self.render_project_host(cx))
                                    .child(title)
                            })
                            .when_some(
                                repository.filter(|_| is_git_enabled),
                                |title_bar, repository| {
                                    title_bar.children(self.render_worktree_and_branch(
                                        repository,
                                        linked_worktree_name,
                                        cx,
                                    ))
                                },
                            )
                    })
            })
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation());

        let in_call = ActiveCall::global(cx).read(cx).room().is_some();
        children.push(
            h_flex()
                .flex_1()
                .min_w_0()
                .h_full()
                .gap_1()
                .when(agent_mode, |row| {
                    row.child(self.agent_navigation_button(navigation_open))
                })
                .child(project_controls)
                .when(in_call, |row| {
                    row.child(self.render_collaborator_list(window, cx))
                })
                .into_any_element(),
        );

        let status = self.client.status();
        let status = &*status.borrow();
        children.push(
            h_flex()
                .flex_none()
                .justify_end()
                .pr_1()
                .gap_1()
                .when(title_bar_settings.show_onboarding_banner, |row| {
                    row.children(self.banner.clone())
                })
                .child(
                    h_flex()
                        .flex_none()
                        .gap_1()
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .when(!agent_mode && !in_call, |row| {
                            row.children(self.workspace.upgrade().and_then(|workspace| {
                                workspace.read(cx).debugger_provider()?.run_toolbar()
                            }))
                        })
                        .children(self.render_layout_controls(width, cx))
                        .when(agent_mode, |row| {
                            row.child(self.agent_editor_button(editor_open))
                        })
                        .child(self.render_call_controls(window, cx))
                        .children(self.render_connection_status(status, cx))
                        .child(self.update_version.clone())
                        .child(workbench::search_button())
                        .when(title_bar_settings.show_user_menu, |this| {
                            this.child(self.render_settings_menu())
                        }),
                )
                .into_any_element(),
        );

        if show_menus {
            self.platform_titlebar.update(cx, |this, _| {
                this.set_button_layout(button_layout);
                this.set_children(
                    self.application_menu
                        .clone()
                        .map(|menu| menu.into_any_element()),
                );
            });

            let height = platform_title_bar_height(window);
            let title_bar_color = self.platform_titlebar.update(cx, |platform_titlebar, cx| {
                platform_titlebar.title_bar_color(window, cx)
            });

            v_flex()
                .w_full()
                .child(self.platform_titlebar.clone().into_any_element())
                .child(
                    h_flex()
                        .bg(title_bar_color)
                        .h(height)
                        .pl_2()
                        .justify_between()
                        .w_full()
                        .children(children),
                )
                .into_any_element()
        } else {
            self.platform_titlebar.update(cx, |this, _| {
                this.set_button_layout(button_layout);
                this.set_children(children);
            });
            self.platform_titlebar.clone().into_any_element()
        }
    }
}

impl TitleBar {
    pub fn new(
        id: impl Into<ElementId>,
        workspace: &Workspace,
        multi_workspace: Option<WeakEntity<MultiWorkspace>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let project = workspace.project().clone();
        let git_store = project.read(cx).git_store().clone();
        let user_store = workspace.app_state().user_store.clone();
        let client = workspace.app_state().client.clone();
        let active_call = ActiveCall::global(cx);

        let platform_style = PlatformStyle::platform();
        let application_menu = match platform_style {
            PlatformStyle::Mac => {
                if option_env!("ZED_USE_CROSS_PLATFORM_MENU").is_some() {
                    Some(cx.new(|cx| ApplicationMenu::new(window, cx)))
                } else {
                    None
                }
            }
            PlatformStyle::Linux | PlatformStyle::Windows => {
                Some(cx.new(|cx| ApplicationMenu::new(window, cx)))
            }
        };

        let mut subscriptions = Vec::new();
        subscriptions.push(
            cx.observe(&workspace.weak_handle().upgrade().unwrap(), |_, _, cx| {
                cx.notify()
            }),
        );

        for dock in workspace.all_docks() {
            subscriptions.push(cx.observe(dock, |_, _, cx| cx.notify()));
        }
        subscriptions.push(cx.observe(&active_call, |this, _, cx| this.active_call_changed(cx)));
        subscriptions.push(
            cx.subscribe(&git_store, move |_, _, event, cx| match event {
                GitStoreEvent::ActiveRepositoryChanged(_)
                | GitStoreEvent::RepositoryUpdated(_, _, true) => {
                    cx.notify();
                }
                _ => {}
            }),
        );
        let github = github::GitHub::shared(cx);
        subscriptions.push(cx.observe(&github, |_, _, cx| cx.notify()));
        subscriptions.push(cx.observe(&user_store, |_a, _, cx| cx.notify()));
        if let Some(workspace_entity) = workspace.weak_handle().upgrade() {
            subscriptions.push(cx.subscribe(
                &workspace_entity,
                |_, _, event: &workspace::Event, cx| {
                    if matches!(
                        event,
                        workspace::Event::WorktreeCreationChanged | workspace::Event::ZoomChanged
                    ) {
                        cx.notify();
                    }
                },
            ));
        }
        subscriptions.push(cx.observe_button_layout_changed(window, |_, _, cx| cx.notify()));
        if let Some(trusted_worktrees) = TrustedWorktrees::try_get_global(cx) {
            subscriptions.push(cx.subscribe(&trusted_worktrees, |_, _, _, cx| {
                cx.notify();
            }));
        }

        let update_version = cx.new(|cx| UpdateVersion::new(cx));
        let platform_titlebar = cx.new(|cx| {
            let mut titlebar = PlatformTitleBar::new(id, cx).without_system_window_tabs();
            if let Some(mw) = multi_workspace.clone() {
                titlebar = titlebar.with_multi_workspace(mw);
            }
            titlebar
        });

        let banner = None;

        let mut this = Self {
            platform_titlebar,
            application_menu,
            workspace: workspace.weak_handle(),
            multi_workspace,
            project,
            user_store,
            github,
            client,
            _subscriptions: subscriptions,
            banner,
            update_version,
            screen_share_popover_handle: PopoverMenuHandle::default(),
            _diagnostics_subscription: None,
        };

        this.observe_diagnostics(cx);

        this
    }

    fn worktree_count(&self, cx: &App) -> usize {
        self.project.read(cx).visible_worktrees(cx).count()
    }

    fn toggle_update_simulation(&mut self, cx: &mut Context<Self>) {
        self.update_version
            .update(cx, |banner, cx| banner.update_simulation(cx));
        cx.notify();
    }

    /// Returns the worktree to display in the title bar.
    /// - Prefer the worktree owning the project's active repository
    /// - Fall back to the first visible worktree
    pub fn effective_active_worktree(&self, cx: &App) -> Option<Entity<project::Worktree>> {
        let project = self.project.read(cx);

        if let Some(repo) = project.active_repository(cx) {
            let repo = repo.read(cx);
            let repo_path = &repo.work_directory_abs_path;

            for worktree in project.visible_worktrees(cx) {
                let worktree_path = worktree.read(cx).abs_path();
                if worktree_path == *repo_path || worktree_path.starts_with(repo_path.as_ref()) {
                    return Some(worktree);
                }
            }
        }

        project.visible_worktrees(cx).next()
    }

    fn get_repository_for_worktree(
        &self,
        worktree: &Entity<project::Worktree>,
        path_style: PathStyle,
        cx: &App,
    ) -> Option<Entity<project::git_store::Repository>> {
        let project = self.project.read(cx);
        let git_store = project.git_store().read(cx);
        let worktree_path = worktree.read(cx).abs_path();

        git_store
            .repositories()
            .values()
            .filter(|repo| {
                let repo_path = &repo.read(cx).work_directory_abs_path;
                worktree_path == *repo_path
                    || path_style.starts_with(&worktree_path, repo_path.as_ref())
            })
            .max_by_key(|repo| repo.read(cx).work_directory_abs_path.as_os_str().len())
            .cloned()
    }

    fn visible_worktrees_in_repository(
        &self,
        repository: &project::git_store::Repository,
        path_style: PathStyle,
        cx: &App,
    ) -> usize {
        let repo_path = &repository.work_directory_abs_path;
        self.project
            .read(cx)
            .visible_worktrees(cx)
            .filter(|worktree| {
                let worktree_path = worktree.read(cx).abs_path();
                worktree_path == *repo_path
                    || path_style.starts_with(&worktree_path, repo_path.as_ref())
            })
            .count()
    }

    fn render_remote_project_connection(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let workspace = self.workspace.clone();

        let options = self.project.read(cx).remote_connection_options(cx)?;
        let host: SharedString = options.display_name().into();

        let (tooltip_title, icon) = match options {
            RemoteConnectionOptions::Ssh(_) => (ui::t("Remote Project"), IconName::Server),
            RemoteConnectionOptions::Wsl(_) => (ui::t("Remote Project"), IconName::Linux),
            RemoteConnectionOptions::Docker(_dev_container_connection) => {
                (ui::t("Dev Container"), IconName::Box)
            }
            #[cfg(any(test, feature = "test-support"))]
            RemoteConnectionOptions::Mock(_) => ("Mock Remote Project", IconName::Server),
        };

        let (indicator_color, meta) = match self.project.read(cx).remote_connection_state(cx)? {
            remote::ConnectionState::Connecting => (
                Color::Info,
                if ui::is_chinese() {
                    format!("正在连接到 {host}")
                } else {
                    format!("Connecting to: {host}")
                },
            ),
            remote::ConnectionState::Connected => (
                Color::Success,
                if ui::is_chinese() {
                    format!("已连接到 {host}")
                } else {
                    format!("Connected to: {host}")
                },
            ),
            remote::ConnectionState::HeartbeatMissed => (
                Color::Warning,
                if ui::is_chinese() {
                    format!("连接 {host} 失败，正在重试…")
                } else {
                    format!("Connection attempt to {host} missed. Retrying...")
                },
            ),
            remote::ConnectionState::Reconnecting => (
                Color::Warning,
                if ui::is_chinese() {
                    format!("与 {host} 的连接已中断，正在重新连接…")
                } else {
                    format!("Lost connection to {host}. Reconnecting...")
                },
            ),
            remote::ConnectionState::Disconnected => (
                Color::Error,
                if ui::is_chinese() {
                    format!("已与 {host} 断开连接")
                } else {
                    format!("Disconnected from {host}")
                },
            ),
        };

        let icon_color = match self.project.read(cx).remote_connection_state(cx)? {
            remote::ConnectionState::Connecting => Color::Info,
            remote::ConnectionState::Connected => Color::Default,
            remote::ConnectionState::HeartbeatMissed => Color::Warning,
            remote::ConnectionState::Reconnecting => Color::Warning,
            remote::ConnectionState::Disconnected => Color::Error,
        };

        let meta = SharedString::from(meta);

        Some(
            PopoverMenu::new("remote-project-menu")
                .menu(move |window, cx| {
                    let workspace_entity = workspace.upgrade()?;
                    let fs = workspace_entity.read(cx).project().read(cx).fs().clone();
                    Some(recent_projects::RemoteServerProjects::popover(
                        fs,
                        workspace.clone(),
                        None,
                        window,
                        cx,
                    ))
                })
                .trigger_with_tooltip(
                    ButtonLike::new("remote_project")
                        .selected_style(ButtonStyle::Tinted(TintColor::Accent))
                        .child(
                            h_flex()
                                .gap_2()
                                .max_w_32()
                                .child(
                                    IconWithIndicator::new(
                                        Icon::new(icon).size(IconSize::Small).color(icon_color),
                                        Some(Indicator::dot().color(indicator_color)),
                                    )
                                    .indicator_border_color(Some(
                                        cx.theme().colors().title_bar_background,
                                    ))
                                    .into_any_element(),
                                )
                                .child(Label::new(host).size(LabelSize::Small).truncate()),
                        ),
                    move |_window, cx| {
                        Tooltip::with_meta(
                            tooltip_title,
                            Some(&OpenRemote::default()),
                            meta.clone(),
                            cx,
                        )
                    },
                )
                .anchor(gpui::Anchor::TopLeft)
                .into_any_element(),
        )
    }

    pub fn render_restricted_mode(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let has_restricted_worktrees =
            TrustedWorktrees::has_restricted_worktrees(&self.project.read(cx).worktree_store(), cx);
        if !has_restricted_worktrees {
            return None;
        }

        let button = Button::new("restricted_mode_trigger", ui::t("Restricted Mode"))
            .style(ButtonStyle::Tinted(TintColor::Warning))
            .label_size(LabelSize::Small)
            .color(Color::Warning)
            .start_icon(
                Icon::new(IconName::Warning)
                    .size(IconSize::Small)
                    .color(Color::Warning),
            )
            .tooltip(|_, cx| {
                Tooltip::with_meta(
                    ui::t("You're in Restricted Mode"),
                    Some(&ToggleWorktreeSecurity),
                    ui::t("Mark this project as trusted and unlock all features"),
                    cx,
                )
            })
            .on_click({
                cx.listener(move |this, _, window, cx| {
                    this.workspace
                        .update(cx, |workspace, cx| {
                            workspace.show_worktree_trust_security_modal(true, window, cx)
                        })
                        .log_err();
                })
            });

        if ui::utils::MACOS_SDK_26_OR_LATER {
            // Make up for Tahoe's traffic light buttons having less spacing around them
            Some(div().child(button).ml_0p5().into_any_element())
        } else {
            Some(button.into_any_element())
        }
    }

    pub fn render_project_host(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if self.project.read(cx).is_via_remote_server() {
            return self.render_remote_project_connection(cx);
        }

        if self.project.read(cx).is_disconnected(cx) {
            return Some(
                Button::new("disconnected", ui::t("Disconnected"))
                    .disabled(true)
                    .color(Color::Disabled)
                    .label_size(LabelSize::Small)
                    .into_any_element(),
            );
        }

        let host = self.project.read(cx).host()?;
        let host_user = self.user_store.read(cx).get_cached_user(host.user_id)?;
        let participant_index = self
            .user_store
            .read(cx)
            .participant_indices()
            .get(&host_user.legacy_id)?;

        Some(
            Button::new("project_owner_trigger", host_user.username.clone())
                .color(Color::Player(participant_index.0))
                .label_size(LabelSize::Small)
                .tab_index(0isize)
                .tooltip(move |_, cx| {
                    let tooltip_title = format!(
                        "{} is sharing this project. Click to follow.",
                        host_user.username
                    );

                    Tooltip::with_meta(tooltip_title, None, ui::t("Click to Follow"), cx)
                })
                .on_click({
                    let host_peer_id = host.peer_id;
                    cx.listener(move |this, _, window, cx| {
                        this.workspace
                            .update(cx, |workspace, cx| {
                                workspace.follow(host_peer_id, window, cx);
                            })
                            .log_err();
                    })
                })
                .into_any_element(),
        )
    }

    fn render_project_name(
        &self,
        name: Option<SharedString>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let workspace = self.workspace.clone();

        let is_project_selected = name.is_some();

        let display_name = if let Some(ref name) = name {
            util::truncate_and_trailoff(name, MAX_PROJECT_NAME_LENGTH)
        } else {
            ui::t("Open Recent Project").to_string()
        };

        let is_sidebar_open = self
            .multi_workspace
            .as_ref()
            .and_then(|mw| mw.upgrade())
            .is_some_and(|mw| mw.read(cx).sidebar_render_state(cx).open);

        let is_threads_list_view_active = self
            .multi_workspace
            .as_ref()
            .and_then(|mw| mw.upgrade())
            .map(|mw| mw.read(cx).is_threads_list_view_active(cx))
            .unwrap_or(false);

        if is_sidebar_open && is_threads_list_view_active {
            return self
                .render_recent_projects_popover(display_name, is_project_selected, cx)
                .into_any_element();
        }

        let focus_handle = workspace
            .upgrade()
            .map(|w| w.read(cx).focus_handle(cx))
            .unwrap_or_else(|| cx.focus_handle());

        let window_project_groups: Vec<_> = self
            .multi_workspace
            .as_ref()
            .and_then(|mw| mw.upgrade())
            .map(|mw| mw.read(cx).project_group_keys())
            .unwrap_or_default();

        PopoverMenu::new("recent-projects-menu")
            .menu(move |window, cx| {
                Some(recent_projects::RecentProjects::popover(
                    workspace.clone(),
                    window_project_groups.clone(),
                    None,
                    focus_handle.clone(),
                    window,
                    cx,
                ))
            })
            .trigger_with_tooltip(
                Button::new("project_name_trigger", display_name)
                    .start_icon(
                        Icon::new(IconName::FolderOpen)
                            .size(IconSize::Small)
                            .color(Color::Accent),
                    )
                    .label_size(LabelSize::Small)
                    .tab_index(0isize)
                    .when(self.worktree_count(cx) > 1, |this| {
                        this.end_icon(
                            Icon::new(IconName::ChevronDown)
                                .size(IconSize::XSmall)
                                .color(Color::Muted),
                        )
                    })
                    .selected_style(ButtonStyle::Tinted(TintColor::Accent))
                    .when(!is_project_selected, |s| s.color(Color::Muted)),
                move |_window, cx| {
                    Tooltip::for_action(
                        ui::t("Recent Projects"),
                        &zed_actions::OpenRecent::default(),
                        cx,
                    )
                },
            )
            .anchor(gpui::Anchor::TopLeft)
            .into_any_element()
    }

    fn render_recent_projects_popover(
        &self,
        display_name: String,
        is_project_selected: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let workspace = self.workspace.clone();

        let focus_handle = workspace
            .upgrade()
            .map(|w| w.read(cx).focus_handle(cx))
            .unwrap_or_else(|| cx.focus_handle());

        let window_project_groups: Vec<_> = self
            .multi_workspace
            .as_ref()
            .and_then(|mw| mw.upgrade())
            .map(|mw| mw.read(cx).project_group_keys())
            .unwrap_or_default();

        PopoverMenu::new("sidebar-title-recent-projects-menu")
            .menu(move |window, cx| {
                Some(recent_projects::RecentProjects::popover(
                    workspace.clone(),
                    window_project_groups.clone(),
                    None,
                    focus_handle.clone(),
                    window,
                    cx,
                ))
            })
            .trigger_with_tooltip(
                Button::new("project_name_trigger", display_name)
                    .start_icon(
                        Icon::new(IconName::FolderOpen)
                            .size(IconSize::Small)
                            .color(Color::Accent),
                    )
                    .label_size(LabelSize::Small)
                    .tab_index(0isize)
                    .when(self.worktree_count(cx) > 1, |this| {
                        this.end_icon(
                            Icon::new(IconName::ChevronDown)
                                .size(IconSize::XSmall)
                                .color(Color::Muted),
                        )
                    })
                    .selected_style(ButtonStyle::Tinted(TintColor::Accent))
                    .when(!is_project_selected, |s| s.color(Color::Muted)),
                move |_window, cx| {
                    Tooltip::for_action(
                        ui::t("Recent Projects"),
                        &zed_actions::OpenRecent::default(),
                        cx,
                    )
                },
            )
            .anchor(gpui::Anchor::TopLeft)
    }

    fn render_worktree_and_branch(
        &self,
        repository: Entity<project::git_store::Repository>,
        linked_worktree_name: Option<SharedString>,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let workspace = self.workspace.upgrade()?;

        let (branch_name, icon_info, is_detached_head) = {
            let repo = repository.read(cx);

            let is_detached_head = repo.branch.is_none();

            let branch_name = repo
                .branch
                .as_ref()
                .map(|branch| branch.name())
                .map(|name| util::truncate_and_trailoff(name, MAX_BRANCH_NAME_LENGTH))
                .or_else(|| {
                    repo.head_commit.as_ref().map(|commit| {
                        commit
                            .sha
                            .chars()
                            .take(MAX_SHORT_SHA_LENGTH)
                            .collect::<String>()
                    })
                });

            let status = repo.status_summary();
            let tracked = status.index + status.worktree;
            let icon_info = if status.conflict > 0 {
                (IconName::Warning, Color::VersionControlConflict)
            } else if tracked.modified > 0 {
                (IconName::SquareDot, Color::VersionControlModified)
            } else if tracked.added > 0 || status.untracked > 0 {
                (IconName::SquarePlus, Color::VersionControlAdded)
            } else if tracked.deleted > 0 {
                (IconName::SquareMinus, Color::VersionControlDeleted)
            } else {
                (IconName::GitBranch, Color::Muted)
            };

            (branch_name, icon_info, is_detached_head)
        };

        let settings = TitleBarSettings::get_global(cx);
        let effective_repository = Some(repository);

        let worktree_label: SharedString = linked_worktree_name.unwrap_or_else(|| "main".into());

        let (creation_in_progress, is_switch) = self
            .workspace
            .upgrade()
            .map(|ws| {
                let creation = ws.read(cx).active_worktree_creation();
                (creation.label.clone(), creation.is_switch)
            })
            .unwrap_or((None, false));
        let is_creating = creation_in_progress.is_some();

        let display_label: SharedString = if let Some(ref name) = creation_in_progress {
            if is_switch {
                if ui::is_chinese() {
                    format!("正在加载 {}…", name)
                } else {
                    format!("Loading {}…", name)
                }
                .into()
            } else {
                if ui::is_chinese() {
                    format!("正在创建 {}…", name)
                } else {
                    format!("Creating {}…", name)
                }
                .into()
            }
        } else {
            worktree_label.clone()
        };

        let worktree_button = settings.show_worktree_name.then(|| {
            let project = self.project.clone();
            let workspace_handle = workspace.downgrade();
            PopoverMenu::new("worktree-picker-menu")
                .menu(move |window, cx| {
                    // When opened from the title bar, focus is on the trigger
                    // button (not a dock), so `focused_dock` is `None`. That's
                    // fine — there's no prior dock focus to restore.
                    Some(cx.new(|cx| {
                        WorktreePicker::new(project.clone(), workspace_handle.clone(), window, cx)
                    }))
                })
                .trigger_with_tooltip(
                    Button::new("worktree_picker_trigger", display_label)
                        .selected_style(ButtonStyle::Tinted(TintColor::Accent))
                        .label_size(LabelSize::Small)
                        .color(Color::Muted)
                        .tab_index(0isize)
                        .loading(is_creating)
                        .start_icon(
                            Icon::new(IconName::GitWorktree)
                                .size(IconSize::XSmall)
                                .color(Color::Muted),
                        ),
                    move |_window, cx| {
                        Tooltip::with_meta(
                            ui::t("Worktree"),
                            Some(&zed_actions::git::Worktree),
                            if ui::is_chinese() {
                                format!("正在使用 {}", worktree_label)
                            } else {
                                format!("Currently In Use: {}", worktree_label)
                            },
                            cx,
                        )
                    },
                )
                .anchor(gpui::Anchor::TopLeft)
        });

        let branch_picker = branch_name.and_then(|branch_name| {
            settings.show_branch_name.then(|| {
                let branch_tooltip_label = branch_name.clone();
                let (branch_icon, branch_icon_color) = if settings.show_branch_status_icon {
                    icon_info
                } else {
                    (IconName::GitBranch, Color::Muted)
                };

                let trigger = if is_detached_head {
                    Button::new("project_branch_trigger", ui::t("Create Branch"))
                        .selected_style(ButtonStyle::Tinted(TintColor::Accent))
                        .label_size(LabelSize::Small)
                        .tab_index(0isize)
                        .start_icon(
                            Icon::new(IconName::GitBranchPlus)
                                .size(IconSize::XSmall)
                                .color(Color::Muted),
                        )
                } else {
                    Button::new("project_branch_trigger", branch_name)
                        .selected_style(ButtonStyle::Tinted(TintColor::Accent))
                        .label_size(LabelSize::Small)
                        .color(Color::Muted)
                        .tab_index(0isize)
                        .start_icon(
                            Icon::new(branch_icon)
                                .size(IconSize::XSmall)
                                .color(branch_icon_color),
                        )
                };

                PopoverMenu::new("branch-menu")
                    .menu(move |window, cx| {
                        git_ui_core::build_branch_picker(
                            workspace.downgrade(),
                            effective_repository.clone(),
                            window,
                            cx,
                        )
                    })
                    .trigger_with_tooltip(trigger, move |_window, cx| {
                        let meta = if is_detached_head {
                            if ui::is_chinese() {
                                format!("HEAD 已分离，当前为 {}", branch_tooltip_label)
                            } else {
                                format!("Detached HEAD: {}", branch_tooltip_label)
                            }
                        } else {
                            if ui::is_chinese() {
                                format!("当前检出 {}", branch_tooltip_label)
                            } else {
                                format!("Currently Checked Out: {}", branch_tooltip_label)
                            }
                        };
                        Tooltip::with_meta(
                            ui::t("Branch & Stash"),
                            Some(&zed_actions::git::Branch),
                            meta,
                            cx,
                        )
                    })
                    .anchor(gpui::Anchor::TopLeft)
            })
        });

        if worktree_button.is_none() && branch_picker.is_none() {
            return None;
        }

        let show_separator = worktree_button.is_some() && branch_picker.is_some();

        Some(
            h_flex()
                .gap_px()
                .children(worktree_button)
                .when(show_separator, |this| {
                    this.child(
                        Label::new("/")
                            .size(LabelSize::Small)
                            .color(Color::Muted)
                            .alpha(0.25),
                    )
                })
                .children(branch_picker)
                .into_any_element(),
        )
    }

    fn active_call_changed(&mut self, cx: &mut Context<Self>) {
        self.observe_diagnostics(cx);
        cx.notify();
    }

    fn observe_diagnostics(&mut self, cx: &mut Context<Self>) {
        let diagnostics = ActiveCall::global(cx)
            .read(cx)
            .room()
            .and_then(|room| room.read(cx).diagnostics().cloned());

        if let Some(diagnostics) = diagnostics {
            self._diagnostics_subscription = Some(cx.observe(&diagnostics, |_, _, cx| cx.notify()));
        } else {
            self._diagnostics_subscription = None;
        }
    }

    fn share_project(&mut self, cx: &mut Context<Self>) {
        let active_call = ActiveCall::global(cx);
        let project = self.project.clone();
        active_call
            .update(cx, |call, cx| call.share_project(project, cx))
            .detach_and_log_err(cx);
    }

    fn unshare_project(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        let active_call = ActiveCall::global(cx);
        let project = self.project.clone();
        active_call
            .update(cx, |call, cx| call.unshare_project(project, cx))
            .log_err();
    }

    fn render_connection_status(
        &self,
        status: &client::Status,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        match status {
            client::Status::ConnectionError
            | client::Status::ConnectionLost
            | client::Status::Reauthenticating
            | client::Status::Reconnecting
            | client::Status::ReconnectionError { .. } => Some(
                div()
                    .id("disconnected")
                    .child(Icon::new(IconName::Disconnected).size(IconSize::Small))
                    .tooltip(Tooltip::text(ui::t("Disconnected from Zed collaboration")))
                    .into_any_element(),
            ),
            client::Status::UpgradeRequired => {
                let auto_updater = auto_update::AutoUpdater::get(cx);
                let label = match auto_updater.map(|auto_update| auto_update.read(cx).status()) {
                    Some(AutoUpdateStatus::Updated { .. }) => {
                        ui::t("Please restart Luma to Collaborate")
                    }
                    Some(AutoUpdateStatus::Installing { .. })
                    | Some(AutoUpdateStatus::Downloading { .. })
                    | Some(AutoUpdateStatus::Checking) => ui::t("Updating..."),
                    Some(AutoUpdateStatus::Idle)
                    | Some(AutoUpdateStatus::Errored { .. })
                    | None => ui::t("Please update Luma to Collaborate"),
                };

                Some(
                    Button::new("connection-status", label)
                        .label_size(LabelSize::Small)
                        .on_click(|_, window, cx| {
                            if let Some(auto_updater) = auto_update::AutoUpdater::get(cx)
                                && auto_updater.read(cx).status().is_updated()
                            {
                                workspace::reload(cx);
                                return;
                            }
                            auto_update::check(&Default::default(), window, cx);
                        })
                        .into_any_element(),
                )
            }
            _ => None,
        }
    }

    fn render_settings_menu(&self) -> impl Element + use<> {
        let github = self.github.clone();
        let workspace = self.workspace.clone();
        let update = self.update_version.clone();
        let label = ui::t("Project and IDE settings");
        PopoverMenu::new("titlebar-settings")
            .trigger_with_tooltip(
                IconButton::new("titlebar-settings", IconName::Gear)
                    .aria_label(label)
                    .tab_index(0isize)
                    .icon_color(Color::Muted),
                Tooltip::text(label),
            )
            .menu(move |window, cx| {
                let owner = workspace.upgrade()?;
                Some(ContextMenu::build(window, cx, |menu, _, cx| {
                    let account = github::GitHub::menu_entry(github.clone(), workspace.clone(), cx);
                    let owner = owner.read(cx);
                    let project = owner.project().read(cx);
                    let active = owner.active_project_path(cx);
                    let mut folders = project
                        .visible_worktrees(cx)
                        .filter(|tree| !tree.read(cx).is_single_file())
                        .peekable();
                    let has_folder = folders.peek().is_some();
                    let show_structure = folders.any(|tree| {
                        let tree = tree.read(cx);
                        active
                            .as_ref()
                            .is_none_or(|path| path.worktree_id == tree.id())
                            && project.has_java_project(tree)
                    });
                    menu.when(show_structure, |menu| {
                        menu.action_with_icon(
                            ui::t("Project Structure…"),
                            IconName::FileTree,
                            Box::new(workspace::OpenProjectStructure::default()),
                        )
                    })
                    .when(has_folder, |menu| {
                        menu.action_with_icon(
                            ui::t("Project Settings…"),
                            IconName::Folder,
                            Box::new(zed_actions::OpenProjectSettings),
                        )
                        .separator()
                    })
                    .action_with_icon(
                        ui::t("Settings"),
                        IconName::Settings,
                        Box::new(zed_actions::OpenSettings),
                    )
                    .action_with_icon(
                        ui::t("Keymap"),
                        IconName::Keyboard,
                        Box::new(zed_actions::OpenKeymap),
                    )
                    .action_with_icon(
                        ui::t("Extensions"),
                        IconName::Blocks,
                        Box::new(zed_actions::Extensions::default()),
                    )
                    .separator()
                    .action_with_icon(
                        ui::t("Themes…"),
                        IconName::Image,
                        Box::new(zed_actions::theme_selector::Toggle::default()),
                    )
                    .action_with_icon(
                        ui::t("Icon Themes…"),
                        IconName::FileCode,
                        Box::new(zed_actions::icon_theme_selector::Toggle::default()),
                    )
                    .when_some(account, |menu, account| menu.separator().item(account))
                    .when(update.read(cx).show_update_in_menu_bar(), |menu| {
                        menu.separator().item(
                            ui::ContextMenuEntry::new(ui::t("Restart to update Luma"))
                                .icon(IconName::Download)
                                .icon_color(Color::Accent)
                                .handler(|_, cx| workspace::reload(cx)),
                        )
                    })
                }))
            })
            .anchor(Anchor::TopRight)
    }
}

fn delta_checkout_identity<'a>(
    worktree_paths: &'a WorktreePaths,
    folder_path: &Path,
    path_style: PathStyle,
) -> Option<(&'a Path, SharedString)> {
    let clone = worktree_paths.delta_clone(folder_path)?;
    let worktree_name = delta_checkout_short_name(clone, folder_path, path_style)?;
    let (source_path, _) = worktree_paths
        .ordered_pairs()
        .find(|(_, folder)| folder.as_path() == folder_path)?;
    Some((source_path, worktree_name))
}

#[cfg(test)]
mod tests {
    use super::*;
    use fs::Fs as _;
    use gpui::{
        AnyWindowHandle, Empty, EntityId, SystemWindowTab, SystemWindowTabController,
        TestAppContext, VisualTestContext,
    };
    use platform_title_bar::SidebarWindowControls;
    use settings::{SidebarSide, TitleBarVisibility};
    use workspace::dock::test::TestAgentPanel;

    fn open_layout_menu(cx: &mut VisualTestContext) {
        let trigger = cx
            .debug_bounds("titlebar-layout-trigger")
            .expect("layout trigger");
        cx.simulate_click(trigger.center(), gpui::Modifiers::none());
        cx.run_until_parked();
        assert!(cx.debug_bounds("MENU_ITEM-Themes…").is_some());
        for preset in [
            "MENU_ITEM-Daily Coding",
            "MENU_ITEM-Investigate Issues",
            "MENU_ITEM-Review Changes",
        ] {
            assert!(cx.debug_bounds(preset).is_none());
        }
    }

    fn select_layout_mode(selector: &'static str, cx: &mut VisualTestContext) {
        let item = cx.debug_bounds(selector).expect("mode");
        cx.simulate_click(item.center(), gpui::Modifiers::none());
        cx.run_until_parked();
        assert!(cx.debug_bounds("MENU_ITEM-Themes…").is_none());
    }

    #[gpui::test]
    async fn agent_workspace_title_bar_switches_modes_and_fits_narrow_windows(
        cx: &mut TestAppContext,
    ) {
        let (workspace, cx) = init_test(TitleBarVisibility::Always, cx).await;
        cx.update_global::<SettingsStore, _>(|store, cx| {
            store.update_user_settings(cx, |settings| {
                settings.title_bar.get_or_insert_default().show_sign_in = Some(true);
            });
        });
        cx.update(|window, cx| {
            window.replace_root(cx, |window, cx| {
                MultiWorkspace::new(workspace.clone(), window, cx)
            });
        });
        cx.simulate_resize(gpui::size(px(1440.), px(800.)));
        cx.run_until_parked();
        assert!(cx.debug_bounds("titlebar-workspace-modes").is_none());
        workspace.update_in(cx, |workspace, window, cx| {
            let agent = cx.new(|cx| TestAgentPanel(cx.focus_handle()));
            workspace.add_panel(agent, window, cx);
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("titlebar-workspace-modes").is_none());
        open_layout_menu(cx);
        assert!(cx.debug_bounds("MENU_ITEM-Left dock").is_none());
        assert!(
            cx.debug_bounds("MENU_ITEM-Focus on Editor").is_some()
                || cx.debug_bounds("MENU_ITEM-Restore Panels").is_some()
        );
        select_layout_mode("MENU_ITEM-Agentic", cx);
        assert!(workspace.read_with(cx, |workspace, _| workspace.is_agent_mode()));
        assert!(cx.debug_bounds("agent-tool-controls").is_none());
        assert!(cx.debug_bounds("agent-editor-tools").is_none());
        let navigation = cx
            .debug_bounds("titlebar-agent-navigation")
            .expect("navigation");
        cx.simulate_click(navigation.center(), gpui::Modifiers::none());
        cx.run_until_parked();
        workspace.update_in(cx, |workspace, window, _| {
            assert!(!workspace.agent_navigation_visible(window));
        });
        let editor = cx.debug_bounds("titlebar-agent-editor").expect("editor");
        cx.simulate_click(editor.center(), gpui::Modifiers::none());
        cx.run_until_parked();
        assert!(workspace.read_with(cx, |workspace, _| workspace.agent_editor_open()));

        for width in [px(1024.), px(736.), px(640.), px(524.)] {
            cx.simulate_resize(gpui::size(width, px(800.)));
            cx.run_until_parked();
            let search = cx.debug_bounds("titlebar-quick-open").expect("search");
            assert!(cx.debug_bounds("titlebar-workspace-modes").is_none());
            let layout = cx.debug_bounds("titlebar-layout-controls").expect("layout");
            let editor = cx.debug_bounds("titlebar-agent-editor").expect("editor");
            assert!(cx.debug_bounds("agent-tool-controls").is_none());
            let tools = cx.debug_bounds("agent-editor-tools").expect("tool windows");
            let area = cx.debug_bounds("agent-editor-region").expect("editor area");
            let settings = cx.debug_bounds("ICON-Gear").expect("settings");
            assert!(layout.right() <= editor.left() && editor.right() <= search.left());
            assert!(search.right() <= settings.left() && search.size.width <= px(36.));
            assert!(tools.top() >= editor.bottom());
            assert!(area.left() <= tools.left() && tools.right() <= area.right());
            assert!(settings.right() <= width);
        }

        open_layout_menu(cx);
        assert!(cx.debug_bounds("MENU_ITEM-Navigation").is_some());
        assert!(cx.debug_bounds("MENU_ITEM-Hide tool area").is_some());
        assert!(cx.debug_bounds("MENU_ITEM-Bottom dock").is_none());
        select_layout_mode("MENU_ITEM-Classic", cx);
        assert!(!workspace.read_with(cx, |workspace, _| workspace.is_agent_mode()));
        assert!(cx.debug_bounds("titlebar-agent-navigation").is_none());
        assert!(cx.debug_bounds("titlebar-agent-editor").is_none());
        assert!(cx.debug_bounds("agent-tool-controls").is_none());
        assert!(cx.debug_bounds("agent-editor-tools").is_none());

        cx.update_global::<SettingsStore, _>(|store, cx| {
            store.update_user_settings(cx, |settings| {
                settings.agent.get_or_insert_default().enabled = Some(false);
            });
        });
        cx.run_until_parked();
        open_layout_menu(cx);
        assert!(cx.debug_bounds("MENU_ITEM-Classic").is_none());
        assert!(cx.debug_bounds("MENU_ITEM-Agentic").is_none());
        let trigger = cx
            .debug_bounds("titlebar-layout-trigger")
            .expect("layout trigger");
        cx.simulate_click(trigger.center(), gpui::Modifiers::none());
        cx.run_until_parked();
        cx.dispatch_action(UseAgenticLayout);
        cx.run_until_parked();
        assert!(!workspace.read_with(cx, |workspace, _| workspace.is_agent_mode()));
    }

    #[gpui::test]
    async fn layout_menu_switches_toolbars_without_opening_docks(cx: &mut TestAppContext) {
        let (workspace, cx) = init_test(TitleBarVisibility::Always, cx).await;
        cx.simulate_resize(gpui::size(px(1240.), px(800.)));
        cx.run_until_parked();
        for enabled in [true, false] {
            assert_eq!(cx.debug_bounds("right-tool-windows").is_some(), enabled);
            open_layout_menu(cx);
            select_layout_mode("MENU_ITEM-Side Toolbars", cx);
            assert_eq!(cx.debug_bounds("right-tool-windows").is_some(), !enabled);
            workspace.read_with(cx, |workspace, cx| {
                assert!(
                    workspace
                        .all_docks()
                        .iter()
                        .all(|dock| !dock.read(cx).is_open())
                );
            });
        }
    }

    #[gpui::test]
    async fn compact_layout_menu_keeps_dock_labels_aligned(cx: &mut TestAppContext) {
        let (workspace, cx) = init_test(TitleBarVisibility::Always, cx).await;
        workspace.update_in(cx, |workspace, window, cx| {
            let agent = cx.new(|cx| TestAgentPanel(cx.focus_handle()));
            workspace.add_panel(agent, window, cx);
        });
        cx.simulate_resize(gpui::size(px(640.), px(800.)));
        cx.run_until_parked();
        open_layout_menu(cx);
        let left = cx
            .debug_bounds("MENU_ITEM-Classic")
            .expect("current mode")
            .left();
        for label in [
            "MENU_ITEM-Agentic",
            "MENU_ITEM-Left dock",
            "MENU_ITEM-Bottom dock",
            "MENU_ITEM-Right dock",
            "MENU_ITEM-Themes…",
        ] {
            let bounds = cx.debug_bounds(label).expect("menu item");
            assert_eq!(bounds.left(), left, "{label}");
        }
        let focus = cx
            .debug_bounds("MENU_ITEM-Focus on Editor")
            .or_else(|| cx.debug_bounds("MENU_ITEM-Restore Panels"))
            .expect("focus action");
        assert_eq!(focus.left(), left);
        let trigger = cx
            .debug_bounds("titlebar-layout-trigger")
            .expect("layout trigger");
        cx.simulate_click(trigger.center(), gpui::Modifiers::none());
        cx.run_until_parked();
        assert!(cx.debug_bounds("MENU_ITEM-Classic").is_none());
    }

    #[gpui::test]
    async fn test_title_bar_visibility(cx: &mut TestAppContext) {
        let (workspace, cx) = init_test(TitleBarVisibility::Never, cx).await;
        assert_eq!(chrome(&workspace, cx), Chrome::HIDDEN);

        set_visibility(Some(TitleBarVisibility::Always), cx);
        assert_eq!(chrome(&workspace, cx), Chrome::SHOWN);
        let title_bar = title_bar_id(&workspace, cx);

        cx.update_global::<SettingsStore, _>(|store, cx| {
            store.update_user_settings(cx, |settings| {
                settings.title_bar.get_or_insert_default().show_menus = Some(true);
            });
        });
        cx.run_until_parked();
        assert_eq!(title_bar_id(&workspace, cx), title_bar);

        toggle_fullscreen(&workspace, cx);
        assert_eq!(
            chrome(&workspace, cx),
            Chrome {
                title_bar: true,
                ..Chrome::HIDDEN
            }
        );

        set_visibility(Some(TitleBarVisibility::HideInFullScreen), cx);
        assert_eq!(chrome(&workspace, cx), Chrome::HIDDEN);

        toggle_fullscreen(&workspace, cx);
        assert_eq!(chrome(&workspace, cx), Chrome::SHOWN);

        toggle_fullscreen(&workspace, cx);
        assert_eq!(chrome(&workspace, cx), Chrome::HIDDEN);

        toggle_fullscreen(&workspace, cx);
        set_visibility(Some(TitleBarVisibility::Never), cx);
        assert_eq!(chrome(&workspace, cx), Chrome::HIDDEN);

        set_visibility(None, cx);
        assert_eq!(chrome(&workspace, cx), Chrome::SHOWN);
    }

    async fn settings_workspace(
        cx: &mut TestAppContext,
    ) -> (Entity<Workspace>, &mut VisualTestContext) {
        let (workspace, cx) = init_test(TitleBarVisibility::Always, cx).await;
        cx.update(|window, cx| {
            window.replace_root(cx, |window, cx| {
                MultiWorkspace::new(workspace.clone(), window, cx)
            });
        });
        cx.simulate_resize(gpui::size(px(1440.), px(800.)));
        (workspace, cx)
    }

    async fn add_settings_folder(
        workspace: &Entity<Workspace>,
        root: &Path,
        files: &[&str],
        cx: &mut VisualTestContext,
    ) -> project::WorktreeId {
        let project = workspace.read_with(&*cx, |workspace, _| workspace.project().clone());
        let fs = project.read_with(&*cx, |project, _| project.fs().as_fake());
        for path in files {
            let file = root.join(path);
            fs.create_dir(file.parent().expect("parent"))
                .await
                .expect("directory");
            fs.insert_file(file, Vec::new()).await;
        }
        let (tree, _) = project
            .update(cx, |project, cx| {
                project.find_or_create_worktree(root, true, cx)
            })
            .await
            .expect("open project");
        workspace
            .read_with(&*cx, |workspace, cx| workspace.worktree_scans_complete(cx))
            .await;
        tree.read_with(&*cx, |tree, _| tree.id())
    }

    fn check_gear(folder: bool, java: bool, case: &str, cx: &mut VisualTestContext) {
        cx.run_until_parked();
        let gear = cx
            .debug_bounds("ICON-Gear")
            .expect("settings gear")
            .center();
        cx.simulate_click(gear, gpui::Modifiers::none());
        cx.run_until_parked();
        assert!(cx.debug_bounds("MENU_ITEM-Settings").is_some());
        assert_eq!(
            cx.debug_bounds("MENU_ITEM-Project Settings…").is_some(),
            folder,
            "{case}"
        );
        assert_eq!(
            cx.debug_bounds("MENU_ITEM-Project Structure…").is_some(),
            java,
            "{case}"
        );
        cx.simulate_click(gear, gpui::Modifiers::none());
        cx.run_until_parked();
    }

    #[gpui::test]
    async fn gear_tracks_java_project_markers_without_a_language_server(cx: &mut TestAppContext) {
        let (workspace, cx) = settings_workspace(cx).await;
        let fs = workspace.read_with(&*cx, |workspace, cx| {
            workspace.project().read(cx).fs().as_fake()
        });
        check_gear(false, false, "empty workspace", cx);
        let root = Path::new(util::path!("/repo"));
        add_settings_folder(
            &workspace,
            root,
            &[
                "Cargo.toml",
                "tooling/Inspector.java",
                "crates/tests/fixtures/app/pom.xml",
                "crates/tests/fixtures/app/src/main/java/Example.java",
                "crates/gradle/fixtures/build.gradle.kts",
                "node_modules/lib/pom.xml",
                "target/generated/Main.java",
            ],
            cx,
        )
        .await;
        check_gear(true, false, "Rust with fixtures", cx);
        for marker in [
            "services/api/pom.xml",
            "build.gradle.kts",
            "settings.gradle",
            "src/org/Main.java",
        ] {
            let file = root.join(marker);
            fs.create_dir(file.parent().expect("parent"))
                .await
                .expect("directory");
            fs.insert_file(&file, Vec::new()).await;
            check_gear(true, true, marker, cx);
            fs.remove_file(&file, Default::default())
                .await
                .expect("remove marker");
            check_gear(true, false, marker, cx);
        }

        // Eclipse metadata is excluded by default. Only indexed files should affect the menu.
        fs.insert_file(root.join(".classpath"), Vec::new()).await;
        check_gear(true, false, "excluded .classpath", cx);
        cx.update_global::<SettingsStore, _>(|store, cx| {
            store.update_user_settings(cx, |settings| {
                settings.project.worktree.file_scan_exclusions =
                    Some(settings::SplicingVec::from(vec!["**/.git".to_owned()]));
            });
        });
        check_gear(true, true, "indexed .classpath", cx);
    }

    #[gpui::test]
    async fn gear_follows_the_active_folder_in_mixed_workspaces(cx: &mut TestAppContext) {
        use workspace::item::test::{TestItem, TestProjectItem};

        let (workspace, cx) = settings_workspace(cx).await;
        let rust = add_settings_folder(
            &workspace,
            Path::new(util::path!("/repo")),
            &["Cargo.toml"],
            cx,
        )
        .await;
        let java = add_settings_folder(
            &workspace,
            Path::new(util::path!("/fixtures/api")),
            &["pom.xml"],
            cx,
        )
        .await;
        check_gear(true, true, "no active file", cx);
        for (id, tree, file, show_structure) in
            [(1, rust, "Cargo.toml", false), (2, java, "pom.xml", true)]
        {
            let item = cx.new(|cx| {
                TestItem::new(cx)
                    .with_project_items(&[TestProjectItem::new_in_worktree(id, file, tree, cx)])
            });
            workspace.update_in(cx, |workspace, window, cx| {
                workspace.add_item_to_active_pane(Box::new(item), None, true, window, cx)
            });
            check_gear(true, show_structure, file, cx);
        }
    }

    #[gpui::test]
    async fn gear_contains_project_settings_appearance_and_github(cx: &mut TestAppContext) {
        let (workspace, cx) = settings_workspace(cx).await;
        add_settings_folder(&workspace, Path::new(util::path!("/app")), &["pom.xml"], cx).await;
        cx.run_until_parked();
        assert!(cx.debug_bounds("github-button").is_none());
        assert!(cx.debug_bounds("ICON-Maximize").is_none());
        assert!(cx.debug_bounds("ICON-Blocks").is_none());
        let gear = cx.debug_bounds("ICON-Gear").expect("settings gear");
        assert!(gear.bottom() < px(60.));
        cx.simulate_click(gear.center(), gpui::Modifiers::none());
        cx.run_until_parked();
        for (label, icon) in [
            ("MENU_ITEM-Project Structure…", "MENU_ICON-FileTree"),
            ("MENU_ITEM-Project Settings…", "MENU_ICON-Folder"),
            ("MENU_ITEM-Settings", "MENU_ICON-Settings"),
            ("MENU_ITEM-Keymap", "MENU_ICON-Keyboard"),
            ("MENU_ITEM-Extensions", "MENU_ICON-Blocks"),
            ("MENU_ITEM-Themes…", "MENU_ICON-Image"),
            ("MENU_ITEM-Icon Themes…", "MENU_ICON-FileCode"),
            ("MENU_ITEM-Sign In with GitHub", "MENU_ICON-Github"),
        ] {
            let row = cx.debug_bounds(label).expect(label);
            let glyph = cx.debug_bounds(icon).expect(icon);
            assert!(
                row.top() <= glyph.center().y && glyph.center().y <= row.bottom(),
                "{icon}"
            );
        }
        let sign_in = cx
            .debug_bounds("MENU_ITEM-Sign In with GitHub")
            .expect("sign in");
        cx.simulate_click(sign_in.center(), gpui::Modifiers::none());
        cx.run_until_parked();
        assert!(cx.debug_bounds("github-dialog").is_some());
        assert!(cx.debug_bounds("MENU_ITEM-Project Structure…").is_none());
    }

    #[gpui::test]
    async fn github_repositories_open_on_github_without_signing_in_to_zed(cx: &mut TestAppContext) {
        let (workspace, cx) = init_test(TitleBarVisibility::Always, cx).await;
        cx.update_global::<SettingsStore, _>(|store, cx| {
            store.update_user_settings(cx, |settings| {
                settings.title_bar.get_or_insert_default().show_sign_in = Some(false);
            });
        });
        cx.update(|window, cx| {
            window.replace_root(cx, |window, cx| {
                MultiWorkspace::new(workspace.clone(), window, cx)
            });
        });
        cx.simulate_resize(gpui::size(px(1400.), px(800.)));
        cx.run_until_parked();
        let gear = cx.debug_bounds("ICON-Gear").expect("settings gear");
        cx.simulate_click(gear.center(), gpui::Modifiers::none());
        cx.run_until_parked();
        assert!(cx.debug_bounds("MENU_ITEM-Settings").is_some());
        assert!(cx.debug_bounds("MENU_ITEM-Sign In with GitHub").is_none());
        cx.simulate_click(gear.center(), gpui::Modifiers::none());
        cx.run_until_parked();
        let github = cx.update(|_, cx| github::GitHub::shared(cx));
        github.update(cx, |github, cx| github.set_test_account(cx));
        cx.run_until_parked();
        let gear = cx.debug_bounds("ICON-Gear").expect("settings gear");
        cx.simulate_click(gear.center(), gpui::Modifiers::none());
        cx.run_until_parked();
        let button = cx
            .debug_bounds("MENU_ITEM-GitHub Repositories")
            .expect("GitHub account");
        cx.simulate_click(button.center(), gpui::Modifiers::default());
        cx.run_until_parked();
        assert!(cx.debug_bounds("github-dialog").is_some());
        let repo = cx.debug_bounds("github-repo-0").expect("first repository");
        cx.simulate_click(repo.center(), gpui::Modifiers::default());
        cx.run_until_parked();
        assert_eq!(
            cx.opened_url().as_deref(),
            Some("https://github.com/example/project")
        );
        github.update(cx, |github, cx| github.disconnect(cx));
        cx.run_until_parked();
        assert!(cx.debug_bounds("github-repo-0").is_none());
        workspace.read_with(cx, |workspace, cx| {
            assert!(workspace.app_state().client.user_id().is_none());
            assert!(!github.read(cx).signed_in());
        });
    }

    #[gpui::test]
    async fn workbench_controls_fit_narrow_title_bar(cx: &mut TestAppContext) {
        let (workspace, cx) = init_test(TitleBarVisibility::Always, cx).await;
        let opened = std::rc::Rc::new(std::cell::Cell::new(0));
        workspace.update(cx, |workspace, _| {
            let opened = opened.clone();
            workspace.register_action(move |_, _: &zed_actions::search::SearchEverywhere, _, _| {
                opened.set(opened.get() + 1);
            });
        });
        cx.update(|window, cx| {
            window.replace_root(cx, |window, cx| {
                MultiWorkspace::new(workspace.clone(), window, cx)
            });
            window.focus(&workspace.focus_handle(cx), cx);
        });
        let mut wide_controls = None;
        for width in [px(1440.), px(640.), px(524.), px(1440.)] {
            cx.simulate_resize(gpui::size(width, px(800.)));
            cx.run_until_parked();
            let search = cx
                .debug_bounds("titlebar-quick-open")
                .expect("Search Everywhere button");
            let layout = cx
                .debug_bounds("titlebar-layout-controls")
                .expect("layout menu");
            assert!(search.size.width > px(0.) && search.size.width <= px(36.));
            assert!(layout.right() <= search.left() && search.right() <= width);
            assert!(search.left() >= width - px(120.));
            if let Some(settings) = cx.debug_bounds("ICON-Gear") {
                assert!(search.right() <= settings.left() && settings.right() <= width);
            }
            let previous = opened.get();
            cx.simulate_click(search.center(), gpui::Modifiers::none());
            cx.run_until_parked();
            assert_eq!(opened.get(), previous + 1);
            if width == px(1440.) {
                assert_eq!(
                    layout.size.width,
                    *wide_controls.get_or_insert(layout.size.width)
                );
            } else {
                assert!(layout.size.width < wide_controls.expect("measured wide controls"));
            }
        }
    }

    #[gpui::test]
    async fn test_window_tabs_stay_mounted_without_title_bar(cx: &mut TestAppContext) {
        let other_window = cx.add_window(|_, _| Empty);
        let (workspace, cx) = init_test(TitleBarVisibility::Never, cx).await;
        workspace.update_in(cx, |_, window, cx| {
            let workspace_window = window.window_handle();
            SystemWindowTabController::add_tab(
                cx,
                workspace_window.window_id(),
                Vec::from([
                    SystemWindowTab::new(SharedString::from("workspace"), workspace_window),
                    SystemWindowTab::new(
                        SharedString::from("other"),
                        AnyWindowHandle::from(other_window),
                    ),
                ]),
            );
            SystemWindowTabController::set_visible(cx, true);
            cx.notify();
        });
        cx.run_until_parked();
        assert_eq!(chrome(&workspace, cx), Chrome::HIDDEN);
        assert!(window_tabs_mounted(cx));

        set_visibility(Some(TitleBarVisibility::HideInFullScreen), cx);
        assert_eq!(chrome(&workspace, cx), Chrome::SHOWN);
        assert!(window_tabs_mounted(cx));

        toggle_fullscreen(&workspace, cx);
        assert_eq!(chrome(&workspace, cx), Chrome::HIDDEN);
        assert!(window_tabs_mounted(cx));
    }

    #[derive(Debug, PartialEq)]
    struct Chrome {
        title_bar: bool,
        left_sidebar: SidebarWindowControls,
        right_sidebar: SidebarWindowControls,
    }

    impl Chrome {
        const SHOWN: Self = Self {
            title_bar: true,
            left_sidebar: SidebarWindowControls {
                traffic_lights: cfg!(target_os = "macos"),
                left: !cfg!(target_os = "macos"),
                right: false,
            },
            right_sidebar: SidebarWindowControls {
                traffic_lights: false,
                left: false,
                right: !cfg!(target_os = "macos"),
            },
        };
        const HIDDEN: Self = Self {
            title_bar: false,
            left_sidebar: NO_WINDOW_CONTROLS,
            right_sidebar: NO_WINDOW_CONTROLS,
        };
    }

    const NO_WINDOW_CONTROLS: SidebarWindowControls = SidebarWindowControls {
        traffic_lights: false,
        left: false,
        right: false,
    };

    #[gpui::test]
    async fn test_delta_checkout_identity(cx: &mut TestAppContext) {
        let (_workspace, cx) = init_test(TitleBarVisibility::Always, cx).await;
        let fs = fs::FakeFs::new(cx.executor());
        let source = Path::new(util::path!("/repo"));
        let clone = Path::new(util::path!("/store/clones/thread-alpha/repo.git"));
        let checkout = Path::new(util::path!("/store/worktrees/thread-alpha/repo"));
        let source_objects = source.join(".git").join("objects");
        for directory in [
            source_objects.clone(),
            clone.join("delta"),
            clone.join("objects").join("info"),
            checkout.to_path_buf(),
        ] {
            fs.create_dir(&directory).await.unwrap();
        }
        for (file, content) in [
            (
                source.join(".git").join("HEAD"),
                "ref: refs/heads/main\n".to_string(),
            ),
            (clone.join("HEAD"), "ref: refs/heads/feature\n".to_string()),
            (clone.join("delta").join("copy-baseline"), String::new()),
            (
                clone.join("objects").join("info").join("alternates"),
                format!("{}\n", source_objects.display()),
            ),
            (
                checkout.join(".git"),
                format!("gitdir: {}\n", clone.display()),
            ),
        ] {
            fs.insert_file(file, content.into_bytes()).await;
        }
        let project = Project::test(fs, [source, checkout], cx).await;
        project
            .update(cx, |project, cx| project.git_scans_complete(cx))
            .await;

        let identities = project.read_with(cx, |project, cx| {
            let worktree_paths = project.worktree_paths(cx);
            [source, checkout].map(|folder_path| {
                delta_checkout_identity(&worktree_paths, folder_path, PathStyle::local())
                    .map(|(source_path, worktree_name)| (source_path.to_path_buf(), worktree_name))
            })
        });
        assert_eq!(
            identities,
            [
                None,
                Some((source.to_path_buf(), SharedString::from("thread-alpha")))
            ]
        );
    }

    async fn init_test(
        visibility: TitleBarVisibility,
        cx: &mut TestAppContext,
    ) -> (Entity<Workspace>, &mut VisualTestContext) {
        cx.update(|cx| {
            let mut settings = SettingsStore::test(cx);
            settings.update_user_settings(cx, |settings| {
                settings.title_bar.get_or_insert_default().show = Some(visibility);
            });
            cx.set_global(settings);
            cx.set_global(db::AppDatabase::test_new());
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            command_palette_hooks::init(cx);
        });
        let project = Project::test(fs::FakeFs::new(cx.executor()), [], cx).await;
        cx.update(|cx| {
            let project = project.read(cx);
            call::init(project.client(), project.user_store(), cx);
            init(cx);
        });
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project, window, cx));
        cx.run_until_parked();
        (workspace, cx)
    }

    fn set_visibility(visibility: Option<TitleBarVisibility>, cx: &mut VisualTestContext) {
        cx.update_global::<SettingsStore, _>(|store, cx| {
            store.update_user_settings(cx, |settings| {
                settings.title_bar.get_or_insert_default().show = visibility;
            });
        });
        cx.run_until_parked();
    }

    fn toggle_fullscreen(workspace: &Entity<Workspace>, cx: &mut VisualTestContext) {
        workspace.update_in(cx, |_, window, _| window.toggle_fullscreen());
        cx.run_until_parked();
    }

    fn chrome(workspace: &Entity<Workspace>, cx: &mut VisualTestContext) -> Chrome {
        workspace.update_in(cx, |workspace, window, cx| Chrome {
            title_bar: workspace.titlebar_item().is_some(),
            left_sidebar: SidebarWindowControls::new(SidebarSide::Left, window, cx),
            right_sidebar: SidebarWindowControls::new(SidebarSide::Right, window, cx),
        })
    }

    fn title_bar_id(workspace: &Entity<Workspace>, cx: &mut VisualTestContext) -> Option<EntityId> {
        workspace.read_with(cx, |workspace, _| {
            workspace.titlebar_item().map(|item| item.entity_id())
        })
    }

    fn window_tabs_mounted(cx: &mut VisualTestContext) -> bool {
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();
        cx.debug_bounds("system-window-tabs")
            .is_some_and(|bounds| bounds.size.height > px(0.))
    }
}
