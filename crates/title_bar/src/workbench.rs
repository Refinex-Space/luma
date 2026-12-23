use gpui::{Action, Anchor, Entity, MouseButton, Window};
use ui::{
    ButtonLike, ContextMenu, ContextMenuEntry, KeyBinding, PopoverMenu, TintColor, Tooltip,
    prelude::*,
};
use util::ResultExt as _;
use workspace::{
    ToggleAllDocks, ToggleFileFinder, Workspace,
    dock::{Dock, DockPosition},
    notifications::NotifyTaskExt as _,
};

use crate::{TitleBar, UseAgenticLayout, UseClassicLayout};

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum TitleBarWidth {
    Compact,
    Narrow,
    Medium,
    Wide,
}

impl TitleBarWidth {
    pub(super) fn for_window(bar: &TitleBar, window: &Window, cx: &App) -> Self {
        let sidebar_width = bar
            .multi_workspace
            .as_ref()
            .and_then(|handle| handle.upgrade())
            .and_then(|entity| {
                let workspace = entity.read(cx);
                workspace
                    .sidebar()
                    .filter(|_| workspace.sidebar_render_state(cx).open)
                    .map(|sidebar| sidebar.width(cx))
            })
            .unwrap_or_default();
        let width = (window.viewport_size().width - sidebar_width) / window.rem_size().max(px(14.));
        if width < 46. {
            Self::Compact
        } else if width < 58. {
            Self::Narrow
        } else if width < 82. {
            Self::Medium
        } else {
            Self::Wide
        }
    }
}

pub(super) fn quick_open(width: TitleBarWidth, cx: &App) -> Div {
    let file_finder = ToggleFileFinder::default();
    let find = ui::t("Find File");
    let palette = ui::t("Command Palette");
    let colors = cx.theme().colors();
    h_flex()
        .debug_selector(|| "titlebar-quick-open".into())
        .flex_none()
        .gap_0p5()
        .px_0p5()
        .rounded_md()
        .border_1()
        .border_color(colors.border_variant)
        .bg(colors.editor_background.opacity(0.68))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .child(
            ButtonLike::new("titlebar-find-file")
                .aria_label(find)
                .tab_index(0isize)
                .height(rems_from_px(24_f32).into())
                .child(
                    Icon::new(IconName::MagnifyingGlass)
                        .size(IconSize::Small)
                        .color(Color::Muted),
                )
                .when(width >= TitleBarWidth::Medium, |button| {
                    button.child(
                        h_flex()
                            .w(if width == TitleBarWidth::Wide {
                                rems(15.)
                            } else {
                                rems(9.)
                            })
                            .justify_between()
                            .gap_2()
                            .child(
                                Label::new(find)
                                    .size(LabelSize::Small)
                                    .color(Color::Muted)
                                    .truncate(),
                            )
                            .child(
                                KeyBinding::for_action(&file_finder, cx)
                                    .size(rems_from_px(11_f32))
                                    .color(Color::Muted),
                            ),
                    )
                })
                .tooltip(Tooltip::for_action_title(find, &file_finder))
                .on_click(move |_, window, cx| {
                    window.dispatch_action(file_finder.boxed_clone(), cx)
                }),
        )
        .child(div().w_px().h_3().bg(colors.border))
        .child(
            IconButton::new("titlebar-command-palette", IconName::Command)
                .icon_size(IconSize::Small)
                .icon_color(Color::Muted)
                .aria_label(palette)
                .tab_index(0isize)
                .tooltip(Tooltip::for_action_title(
                    palette,
                    &zed_actions::command_palette::Toggle,
                ))
                .on_click(|_, window, cx| {
                    window.dispatch_action(zed_actions::command_palette::Toggle.boxed_clone(), cx)
                }),
        )
}

fn dock_visible(dock: &Dock, workspace: &Workspace) -> bool {
    dock.visible_panel().is_some_and(|panel| {
        workspace
            .zoomed_item()
            .and_then(|item| item.upgrade())
            .is_none_or(|zoomed| zoomed.entity_id() == panel.panel_id())
    })
}

fn dock_button(position: DockPosition, workspace: &Workspace, cx: &App) -> ButtonLike {
    let dock = workspace.dock_at_position(position).read(cx);
    let (id, label) = match position {
        DockPosition::Left => ("toggle-left-dock", ui::t("Toggle Left Dock")),
        DockPosition::Bottom => ("toggle-bottom-dock", ui::t("Toggle Bottom Dock")),
        DockPosition::Right => ("toggle-right-dock", ui::t("Toggle Right Dock")),
    };
    let open = dock_visible(dock, workspace);
    let colors = cx.theme().colors();
    let stroke = if open {
        colors.icon_accent
    } else {
        colors.icon_muted
    };
    let action = dock.toggle_action();
    let pane = div()
        .absolute()
        .bg(stroke.opacity(if open { 0.28 } else { 0.0 }))
        .border_color(stroke)
        .map(|div| match position {
            DockPosition::Left => div.left_0().h_full().w_1().border_r_1(),
            DockPosition::Bottom => div.bottom_0().w_full().h_1().border_t_1(),
            DockPosition::Right => div.right_0().h_full().w_1().border_l_1(),
        });
    ButtonLike::new(id)
        .aria_label(label)
        .tab_index(0isize)
        .toggle_state(open)
        .selected_style(ButtonStyle::Subtle)
        .width(rems_from_px(26_f32))
        .height(rems_from_px(26_f32).into())
        .child(
            div()
                .relative()
                .w(rems_from_px(15_f32))
                .h(rems_from_px(13_f32))
                .rounded(px(2.5))
                .border_1()
                .border_color(stroke)
                .child(pane),
        )
        .disabled(!dock.has_enabled_panel(cx))
        .tooltip(Tooltip::for_action_title(label, action.as_ref()))
        .on_click(move |_, window, cx| window.dispatch_action(action.boxed_clone(), cx))
}

fn focus_entry(workspace: &Workspace, cx: &App) -> (&'static str, bool, bool) {
    let collapsed = workspace
        .all_docks()
        .iter()
        .all(|dock| !dock.read(cx).is_open());
    let available = !collapsed || workspace.can_restore_docks();
    let label = if collapsed && available {
        ui::t("Restore Panels")
    } else {
        ui::t("Focus on Editor")
    };
    (label, collapsed, available)
}

fn layout_toggle(label: &'static str, action: Box<dyn Action>, checked: bool) -> ContextMenuEntry {
    ContextMenuEntry::new(label)
        .toggleable(IconPosition::End, checked)
        .action(action.boxed_clone())
        .handler(move |window, cx| window.dispatch_action(action.boxed_clone(), cx))
}

fn layout_menu(
    workspace: &Entity<Workspace>,
    show_dock_buttons: bool,
    window: &mut Window,
    cx: &mut App,
) -> Entity<ContextMenu> {
    ContextMenu::build(window, cx, |mut menu, window, cx| {
        let state = workspace.read(cx);
        let agent_mode = state.is_agent_mode();
        if state.agent_mode_available(cx) {
            menu = menu
                .item(layout_toggle(
                    ui::t("Classic"),
                    Box::new(UseClassicLayout),
                    !agent_mode,
                ))
                .item(layout_toggle(
                    ui::t("Agentic"),
                    Box::new(UseAgenticLayout),
                    agent_mode,
                ))
                .separator();
        }
        if !agent_mode {
            use settings::Settings as _;
            let tools = &workspace::WorkspaceSettings::get_global(cx).tool_windows;
            let enabled = tools.sidebars.unwrap_or(true);
            let handle = workspace.downgrade();
            let fs = state.app_state().fs.clone();
            menu = menu.toggleable_entry(
                ui::t("Side Toolbars"),
                enabled,
                IconPosition::End,
                None,
                move |window, cx| {
                    let fs = fs.clone();
                    let result = settings::update_settings_file_with_completion(
                        fs,
                        cx,
                        move |content, _| {
                            content
                                .workspace
                                .tool_windows
                                .get_or_insert_default()
                                .sidebars = Some(!enabled);
                        },
                    );
                    cx.spawn(async move |_| -> anyhow::Result<()> { result.await? })
                        .detach_and_notify_err(handle.clone(), window, cx);
                },
            );
            if enabled && (tools.buttons.is_some() || tools.maven_dock.is_some()) {
                let handle = workspace.downgrade();
                let fs = state.app_state().fs.clone();
                menu = menu.entry(
                    ui::t("Reset Tool Buttons and Maven Dock"),
                    None,
                    move |window, cx| {
                        let fs = fs.clone();
                        let result =
                            settings::update_settings_file_with_completion(fs, cx, |content, _| {
                                let settings =
                                    content.workspace.tool_windows.get_or_insert_default();
                                settings.buttons = None;
                                settings.maven_dock = None;
                            });
                        cx.spawn(async move |_| -> anyhow::Result<()> { result.await? })
                            .detach_and_notify_err(handle.clone(), window, cx);
                    },
                );
            }
            menu = menu.separator();
        }
        if !show_dock_buttons {
            if !agent_mode {
                let (label, _, available) = focus_entry(state, cx);
                menu = menu.action_disabled_when(!available, label, ToggleAllDocks.boxed_clone());
            }
            for dock in state.all_docks() {
                let dock = dock.read(cx);
                let (label, checked, disabled) = match dock.position() {
                    DockPosition::Left if agent_mode => (
                        ui::t("Navigation"),
                        state.agent_navigation_visible(window),
                        false,
                    ),
                    DockPosition::Right if agent_mode => {
                        let open = state.agent_editor_open();
                        (
                            if open {
                                ui::t("Hide tool area")
                            } else {
                                ui::t("Show tool area")
                            },
                            open,
                            false,
                        )
                    }
                    DockPosition::Bottom if agent_mode => continue,
                    position => {
                        let label = match position {
                            DockPosition::Left => ui::t("Left dock"),
                            DockPosition::Bottom => ui::t("Bottom dock"),
                            DockPosition::Right => ui::t("Right dock"),
                        };
                        (
                            label,
                            dock_visible(dock, state),
                            !dock.has_enabled_panel(cx),
                        )
                    }
                };
                menu = menu
                    .item(layout_toggle(label, dock.toggle_action(), checked).disabled(disabled));
            }
            menu = menu.separator();
        }
        let handle = workspace.downgrade();
        menu.submenu(
            ui::t("Interface Density (Preview)"),
            move |mut menu, _, cx| {
                let current = theme::theme_settings(cx).ui_density(cx);
                for (label, value, active) in [
                    (
                        ui::t("Compact"),
                        settings::UiDensity::Compact,
                        theme::UiDensity::Compact,
                    ),
                    (
                        ui::t("Default"),
                        settings::UiDensity::Default,
                        theme::UiDensity::Default,
                    ),
                    (
                        ui::t("Comfortable"),
                        settings::UiDensity::Comfortable,
                        theme::UiDensity::Comfortable,
                    ),
                ] {
                    let handle = handle.clone();
                    menu = menu.toggleable_entry(
                        label,
                        current == active,
                        IconPosition::End,
                        None,
                        move |window, cx| {
                            if current == active {
                                return;
                            }
                            let fs = <dyn fs::Fs>::global(cx);
                            let result = settings::update_settings_file_with_completion(
                                fs,
                                cx,
                                move |settings, _| settings.theme.ui_density = Some(value),
                            );
                            cx.spawn(async move |_| -> anyhow::Result<()> { result.await? })
                                .detach_and_notify_err(handle.clone(), window, cx);
                        },
                    );
                }
                menu
            },
        )
        .action(
            ui::t("Themes…"),
            zed_actions::theme_selector::Toggle::default().boxed_clone(),
        )
    })
}

impl TitleBar {
    pub(super) fn agent_navigation_button(&self, visible: bool) -> Div {
        let workspace = self.workspace.clone();
        let label = if visible {
            ui::t("Hide Navigation")
        } else {
            ui::t("Show Navigation")
        };
        div()
            .debug_selector(|| "titlebar-agent-navigation".into())
            .flex_none()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(
                IconButton::new(
                    "toggle-agent-navigation",
                    IconName::ThreadsSidebarLeftClosed,
                )
                .selected_icon(IconName::ThreadsSidebarLeftOpen)
                .toggle_state(visible)
                .selected_style(ButtonStyle::Subtle)
                .icon_color(Color::Muted)
                .aria_label(label)
                .aria_expanded(visible)
                .tab_index(0isize)
                .tooltip(Tooltip::for_action_title(label, &workspace::ToggleLeftDock))
                .on_click(move |_, window, cx| {
                    workspace
                        .update(cx, |workspace, cx| {
                            workspace.toggle_agent_navigation(window, cx)
                        })
                        .log_err();
                }),
            )
    }

    pub(super) fn agent_editor_button(&self, open: bool) -> Div {
        let workspace = self.workspace.clone();
        let label = if open {
            ui::t("Hide tool area")
        } else {
            ui::t("Show tool area")
        };
        div()
            .debug_selector(|| "titlebar-agent-editor".into())
            .flex_none()
            .child(
                IconButton::new("toggle-agent-editor", IconName::ThreadsSidebarRightClosed)
                    .selected_icon(IconName::ThreadsSidebarRightOpen)
                    .toggle_state(open)
                    .selected_style(ButtonStyle::Tinted(TintColor::Accent))
                    .icon_color(Color::Muted)
                    .aria_label(label)
                    .aria_expanded(open)
                    .tab_index(0isize)
                    .tooltip(Tooltip::for_action_title(
                        label,
                        &workspace::ToggleRightDock,
                    ))
                    .on_click(move |_, window, cx| {
                        workspace
                            .update(cx, |workspace, cx| {
                                workspace.toggle_agent_editor(window, cx)
                            })
                            .log_err();
                    }),
            )
    }

    pub(super) fn render_layout_controls(
        &self,
        width: TitleBarWidth,
        cx: &App,
    ) -> Option<impl IntoElement + use<>> {
        let workspace = self.workspace.upgrade()?;
        let state = workspace.read(cx);
        let show_dock_buttons = width >= TitleBarWidth::Medium && !state.is_agent_mode();
        let (focus_label, collapsed, available) = focus_entry(state, cx);
        let label = ui::t("Layout");
        let handle = workspace.downgrade();
        let trigger = ButtonLike::new("titlebar-layout-trigger")
            .tab_index(0isize)
            .aria_label(ui::t("Workspace Layout"))
            .child(Icon::new(IconName::Screen).size(IconSize::Medium))
            .when(width >= TitleBarWidth::Medium, |button| {
                button.child(Label::new(label).size(LabelSize::Small))
            })
            .child(
                Icon::new(IconName::ChevronDown)
                    .size(IconSize::XSmall)
                    .color(Color::Muted),
            );
        Some(
            h_flex()
                .debug_selector(|| "titlebar-layout-controls".into())
                .flex_none()
                .gap_0p5()
                .child(
                    div()
                        .debug_selector(|| "titlebar-layout-trigger".into())
                        .child(
                            PopoverMenu::new("titlebar-layout-menu")
                                .trigger_with_tooltip(
                                    trigger,
                                    Tooltip::text(ui::t("Workspace Layout")),
                                )
                                .menu(move |window, cx| {
                                    Some(layout_menu(
                                        &handle.upgrade()?,
                                        show_dock_buttons,
                                        window,
                                        cx,
                                    ))
                                })
                                .anchor(Anchor::TopRight),
                        ),
                )
                .when(show_dock_buttons, |row| {
                    row.children(
                        state
                            .all_docks()
                            .map(|dock| dock_button(dock.read(cx).position(), state, cx)),
                    )
                    .child(
                        IconButton::new(
                            "titlebar-focus-editor",
                            if collapsed && available {
                                IconName::Minimize
                            } else {
                                IconName::Maximize
                            },
                        )
                        .tab_index(0isize)
                        .aria_label(focus_label)
                        .icon_color(Color::Muted)
                        .disabled(!available)
                        .tooltip(Tooltip::for_action_title(focus_label, &ToggleAllDocks))
                        .on_click(|_, window, cx| {
                            window.dispatch_action(ToggleAllDocks.boxed_clone(), cx)
                        }),
                    )
                })
                .child(ui::Divider::vertical().color(ui::DividerColor::Border)),
        )
    }
}
