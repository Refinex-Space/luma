use crate::{
    Event, Workspace,
    dock::{DockPosition, PanelButtons},
};
use gpui::{App, Context, Focusable, Window, canvas, point, px};
use ui::prelude::*;
use util::ResultExt as _;

pub fn settings_menu(id: &'static str, anchor: gpui::Anchor, rail: bool) -> impl IntoElement {
    ui::PopoverMenu::new(id)
        .trigger_with_tooltip(
            IconButton::new(id, IconName::Gear)
                .aria_label(ui::t("Project and IDE settings"))
                .tab_index(0isize)
                .icon_color(Color::Muted)
                .when(rail, |button| {
                    button
                        .icon_size(IconSize::Custom(rems_from_px(19_f32)))
                        .width(tool_button_size())
                        .size(ButtonSize::Large)
                }),
            ui::Tooltip::text(ui::t("Project and IDE settings")),
        )
        .menu(|window, cx| {
            Some(ui::ContextMenu::build(window, cx, |menu, _, _| {
                menu.action_with_icon(
                    ui::t("Project Structure…"),
                    IconName::FileTree,
                    Box::new(crate::OpenProjectStructure::default()),
                )
                .action_with_icon(
                    ui::t("Project Settings…"),
                    IconName::Folder,
                    Box::new(zed_actions::OpenProjectSettings),
                )
                .separator()
                .action_with_icon(
                    ui::t("Settings"),
                    IconName::Settings,
                    Box::new(zed_actions::OpenSettings),
                )
                .action(ui::t("Keymap"), Box::new(zed_actions::OpenKeymap))
                .action(
                    ui::t("Extensions"),
                    Box::new(zed_actions::Extensions::default()),
                )
                .separator()
                .action(
                    ui::t("Themes…"),
                    Box::new(zed_actions::theme_selector::Toggle::default()),
                )
                .action(
                    ui::t("Icon Themes…"),
                    Box::new(zed_actions::icon_theme_selector::Toggle::default()),
                )
            }))
        })
        .anchor(anchor)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WorkbenchLayout {
    Coding,
    Inspect,
    Review,
}

// Indexed in Workspace::all_docks order. None closes that dock.
type Targets = [Option<usize>; 3];

const TWO_SIDE_DOCK_MIN_WIDTH: gpui::Pixels = px(1060.);
pub(super) const TOOL_BAR_INSET: Pixels = px(3.);

pub(super) fn tool_button_size() -> Rems {
    rems_from_px(34_f32)
}

impl WorkbenchLayout {
    fn targets(
        self,
        find: impl Fn(&str) -> Option<(usize, usize)>,
        visible_agent: Option<(usize, usize)>,
    ) -> Option<Targets> {
        let mut targets = [None; 3];
        let (dock, panel) = find(match self {
            Self::Coding | Self::Inspect => "Project Panel",
            Self::Review => "GitPanel",
        })?;
        *targets.get_mut(dock)? = Some(panel);
        if self == Self::Inspect {
            let (dock, panel) = find("CodeQualityPanel")?;
            if targets.get_mut(dock)?.replace(panel).is_some() {
                return None;
            }
            // Activating a hidden agent can initialize a terminal and run its startup command.
            if let Some((dock, panel)) = visible_agent {
                targets.get_mut(dock)?.get_or_insert(panel);
            }
        }
        Some(targets)
    }
}

impl Workspace {
    fn layout_targets(&self, layout: WorkbenchLayout, cx: &App) -> Option<Targets> {
        let docks = self.all_docks().map(|handle| handle.read(cx));
        let find = |name: &str| {
            docks.iter().enumerate().find_map(|(index, dock)| {
                dock.enabled_panel_index(name, cx)
                    .map(|panel| (index, panel))
            })
        };
        let visible_agent = find("AgentPanel").filter(|&(index, panel)| {
            docks
                .get(index)
                .is_some_and(|dock| dock.is_open() && dock.active_panel_index() == Some(panel))
        });
        layout.targets(find, visible_agent)
    }

    pub(super) fn fit_side_docks(
        &self,
        requested: Option<DockPosition>,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let width = self.bounds.size.width;
        let left = self.left_dock.read(cx);
        let right = self.right_dock.read(cx);
        let keep = if width > px(0.)
            && width < TWO_SIDE_DOCK_MIN_WIDTH
            && left.is_open()
            && right.is_open()
            && left.active_panel().is_some()
            && right.active_panel().is_some()
        {
            // Prefer an explicitly revealed side, and never switch sides on a
            // background panel update or because the user returned to the editor.
            Some(if !left.is_visible() {
                DockPosition::Right
            } else if !right.is_visible() {
                DockPosition::Left
            } else {
                self.zoomed_position
                    .filter(|p| *p != DockPosition::Bottom)
                    .or_else(|| {
                        self.focused_dock_position(window, cx)
                            .filter(|p| *p != DockPosition::Bottom)
                    })
                    .or(requested)
                    .unwrap_or(DockPosition::Left)
            })
        } else {
            None
        };
        for dock in [&self.left_dock, &self.right_dock] {
            let state = dock.read(cx);
            let visible = keep.is_none_or(|position| state.position() == position);
            if state.is_open() && state.is_visible() != visible {
                dock.update(cx, |dock, cx| dock.set_hidden_for_width(!visible, cx));
                cx.notify();
            }
        }
    }

    pub fn can_restore_docks(&self) -> bool {
        !self.last_open_dock_positions.is_empty()
    }

    pub fn can_apply_layout(&self, layout: WorkbenchLayout, cx: &App) -> bool {
        self.layout_targets(layout, cx).is_some()
    }

    pub fn matches_layout(&self, layout: WorkbenchLayout, cx: &App) -> bool {
        self.zoomed.is_none()
            && !self.is_pane_maximized()
            && self.layout_targets(layout, cx).is_some_and(|targets| {
                self.all_docks()
                    .into_iter()
                    .zip(targets)
                    .all(|(dock, target)| {
                        let dock = dock.read(cx);
                        dock.is_open() == target.is_some()
                            && (target.is_none() || dock.active_panel_index() == target)
                    })
            })
    }

    pub fn apply_layout(
        &mut self,
        layout: WorkbenchLayout,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(targets) = self.layout_targets(layout, cx) else {
            return;
        };
        if self.is_agent_mode() {
            self.set_agent_mode(false, window, cx);
        }
        self.apply_dock_targets(targets, window, cx);
    }

    fn apply_dock_targets(
        &mut self,
        targets: Targets,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.maximized_pane = None;
        if self.zoomed.take().is_some() {
            self.zoomed_position = None;
            for pane in &self.panes {
                if pane.read(cx).is_zoomed() {
                    pane.update(cx, |pane, cx| pane.set_zoomed(false, cx));
                }
            }
            cx.emit(Event::ZoomChanged);
        }
        let focused = self.focused_dock_position(window, cx);
        let mut keep_focus = false;
        for (handle, target) in self.all_docks().into_iter().zip(targets) {
            handle.update(cx, |dock, cx| {
                if focused == Some(dock.position())
                    && target.is_some()
                    && dock.active_panel_index() == target
                {
                    keep_focus = true;
                }
                dock.zoom_out(window, cx);
                dock.apply_layout_target(target, window, cx);
            });
        }
        if !keep_focus {
            window.focus(&self.active_pane.focus_handle(cx), cx);
        }
        self.save_open_dock_positions(cx);
        self.serialize_workspace(window, cx);
        cx.notify();
    }
}

pub(super) fn stripe_button_size() -> Rems {
    rems_from_px(28_f32)
}

pub(super) struct ToolBars {
    left_top: gpui::Entity<PanelButtons>,
    left_bottom: gpui::Entity<PanelButtons>,
    right_top: gpui::Entity<PanelButtons>,
    right_bottom: gpui::Entity<PanelButtons>,
    pub top: gpui::Entity<PanelButtons>,
    pub bottom: gpui::Entity<PanelButtons>,
}

impl ToolBars {
    pub fn new(docks: [gpui::Entity<crate::dock::Dock>; 3], cx: &mut App) -> Self {
        use settings::ToolWindowPosition::*;
        let mut group = |slot| cx.new(|cx| PanelButtons::group(&docks, slot, cx));
        Self {
            left_top: group(LeftTop),
            left_bottom: group(LeftBottom),
            right_top: group(RightTop),
            right_bottom: group(RightBottom),
            top: group(Top),
            bottom: group(Bottom),
        }
    }

    pub fn sidebar(&self, left: bool, navigation: Vec<AnyElement>) -> impl IntoElement + use<> {
        let (id, top, bottom) = if left {
            ("left-tool-windows", &self.left_top, &self.left_bottom)
        } else {
            ("right-tool-windows", &self.right_top, &self.right_bottom)
        };
        let command =
            |id: &'static str, icon, label: &'static str, action: Box<dyn gpui::Action>| {
                IconButton::new(id, icon)
                    .icon_size(IconSize::Custom(rems_from_px(17_f32)))
                    .icon_color(Color::Muted)
                    .width(stripe_button_size())
                    .size(ButtonSize::Medium)
                    .aria_label(label)
                    .tab_index(0isize)
                    .tooltip(ui::Tooltip::for_action_title(label, action.as_ref()))
                    .on_click(move |_, window, cx| window.dispatch_action(action.boxed_clone(), cx))
            };
        v_flex()
            .id(id)
            .debug_selector(|| id.into())
            .role(gpui::Role::Toolbar)
            .aria_label(if left {
                ui::t("Left Tools")
            } else {
                ui::t("Right Tools")
            })
            .tab_group()
            .flex_none()
            .w(stripe_button_size())
            .h_full()
            .py(px(2.))
            .overflow_y_scroll()
            .when(left, |bar| bar.mr(crate::dock::SIDE_GAP))
            .when(!left, |bar| bar.ml(crate::dock::SIDE_GAP))
            .child(
                v_flex()
                    .items_center()
                    .gap(px(4.))
                    .flex_grow(1.)
                    .flex_shrink_0()
                    .child(top.clone())
                    .children(navigation)
                    .child(crate::dock::tool_drop_zone(if left {
                        settings::ToolWindowPosition::LeftTop
                    } else {
                        settings::ToolWindowPosition::RightTop
                    })),
            )
            .child(
                v_flex()
                    .items_center()
                    .gap(px(4.))
                    .flex_grow(1.)
                    .flex_shrink_0()
                    .child(crate::dock::tool_drop_zone(if left {
                        settings::ToolWindowPosition::LeftBottom
                    } else {
                        settings::ToolWindowPosition::RightBottom
                    }))
                    .child(bottom.clone())
                    .when(!left, |bar| {
                        bar.child(command(
                            "rail-extensions",
                            IconName::Blocks,
                            ui::t("Extensions"),
                            Box::new(zed_actions::Extensions::default()),
                        ))
                        .child(settings_menu(
                            "rail-settings",
                            gpui::Anchor::BottomRight,
                            true,
                        ))
                    }),
            )
    }
}

pub(super) fn tool_bar(
    panels: gpui::Entity<PanelButtons>,
    navigation: Vec<AnyElement>,
    cx: &App,
) -> impl IntoElement + use<> {
    let command = |id: &'static str, icon, label: &'static str, action: Box<dyn gpui::Action>| {
        IconButton::new(id, icon)
            .icon_size(IconSize::Custom(rems_from_px(19_f32)))
            .icon_color(Color::Muted)
            .width(tool_button_size())
            .size(ButtonSize::Large)
            .aria_label(label)
            .tab_index(0isize)
            .tooltip(ui::Tooltip::for_action_title(label, action.as_ref()))
            .on_click(move |_, window, cx| window.dispatch_action(action.boxed_clone(), cx))
    };
    v_flex()
        .id("tool-window-bar")
        .role(gpui::Role::Toolbar)
        .aria_label(ui::t("Tool Windows"))
        .tab_group()
        .flex_none()
        .h_full()
        .mr(crate::dock::DOCK_GAP)
        .pt(px(1.))
        .gap_1()
        .child(
            v_flex()
                .id("tool-window-list")
                .flex_1()
                .min_h_0()
                .gap_1()
                .overflow_y_scroll()
                .child(panels)
                .children(navigation),
        )
        .child(div().mx_1p5().h_px().bg(cx.theme().colors().border))
        .child(command(
            "rail-extensions",
            IconName::Blocks,
            ui::t("Extensions"),
            Box::new(zed_actions::Extensions::default()),
        ))
        .child(settings_menu(
            "rail-settings",
            gpui::Anchor::BottomLeft,
            true,
        ))
}

// GPUI clips child views to a rectangular content mask. Paint only the four
// outside corners so cached editors and panels keep their own backgrounds.
pub(super) fn frame(sidebars: bool, cx: &App) -> impl IntoElement {
    let colors = cx.theme().colors();
    let background = colors.background;
    let border = colors.border.opacity(if sidebars { 0.32 } else { 0.75 });
    canvas(
        |_, _, _| (),
        move |bounds, _, window, _| {
            let radius = px(if sidebars { 10. } else { 9. })
                .min(bounds.size.width * 0.5)
                .min(bounds.size.height * 0.5);
            if radius < px(1.) {
                return;
            }
            let mut corners = gpui::PathBuilder::fill();
            for (corner, x, y) in [
                (bounds.origin, 1., 1.),
                (bounds.top_right(), -1., 1.),
                (bounds.bottom_left(), 1., -1.),
                (bounds.bottom_right(), -1., -1.),
            ] {
                let dx = radius * x;
                let dy = radius * y;
                corners.move_to(corner);
                corners.line_to(point(corner.x + dx, corner.y));
                corners.cubic_bezier_to(
                    point(corner.x, corner.y + dy),
                    point(corner.x + dx * 0.448, corner.y),
                    point(corner.x, corner.y + dy * 0.448),
                );
                corners.close();
            }
            if let Some(path) = corners.build().log_err() {
                window.paint_path(path, background);
            }
            window.paint_quad(
                gpui::outline(bounds, border, gpui::BorderStyle::Solid).corner_radii(radius),
            );
        },
    )
    .absolute()
    .inset_0()
    .size_full()
}

#[cfg(test)]
mod tests {
    use super::WorkbenchLayout::*;

    #[test]
    fn layouts_follow_moved_panels_and_ignore_hidden_agents() {
        let find = |name: &str| match name {
            "Project Panel" => Some((2, 1)),
            "CodeQualityPanel" => Some((1, 2)),
            "GitPanel" => Some((0, 1)),
            _ => None,
        };
        assert_eq!(Coding.targets(find, None), Some([None, None, Some(1)]));
        assert_eq!(Inspect.targets(find, None), Some([None, Some(2), Some(1)]));
        assert_eq!(
            Inspect.targets(find, Some((0, 3))),
            Some([Some(3), Some(2), Some(1)])
        );
        assert_eq!(
            Review.targets(find, Some((0, 3))),
            Some([Some(1), None, None])
        );
        assert_eq!(
            Inspect.targets(find, Some((2, 3))),
            Some([None, Some(2), Some(1)])
        );
        assert_eq!(Inspect.targets(|_| Some((1, 0)), None), None);
        assert_eq!(Review.targets(|_| None, None), None);
    }
}
