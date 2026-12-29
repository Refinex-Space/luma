use crate::{
    Event, Workspace,
    dock::{DockPosition, PanelButtons},
};
use gpui::{
    App, Bounds, Context, Focusable, Hsla, Point, Window, canvas, fill, linear_color_stop,
    linear_gradient, point, px, rgb, size,
};
use std::{cell::Cell, rc::Rc};
use ui::prelude::*;
use util::ResultExt as _;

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

// Keep a project's hue stable across appearance changes without storing a color
// assignment in the workspace database or depending on the order windows open.
const PROJECT_TINTS: [(u32, u32); 9] = [
    (0xf7d7cb, 0x664832),
    (0xf5e6b8, 0x5e4724),
    (0xe2f2c9, 0x45522f),
    (0xcbe4f7, 0x335661),
    (0xd4d2fc, 0x394773),
    (0xecd3f5, 0x613861),
    (0xe4d3f5, 0x503d70),
    (0xcef0e9, 0x325959),
    (0xceedd4, 0x365439),
];

pub(super) struct ProjectGradient {
    base: Hsla,
    peak: Hsla,
    origin: Cell<Point<Pixels>>,
    title_center: Cell<Option<Pixels>>,
}

impl ProjectGradient {
    const REACH: Pixels = px(600.);
    const HEIGHT: Pixels = px(300.);

    fn new(theme: &theme::Theme, name: &str, active: bool) -> Option<Self> {
        let colors = theme.colors();
        let base = colors.background;
        // Explicit title-bar colors and translucent workspaces own their own background.
        if !theme.is_luma()
            || name.is_empty()
            || !base.is_opaque()
            || colors.title_bar_background != base
            || colors.title_bar_inactive_background != base
        {
            return None;
        }
        let hash = name.bytes().fold(0u32, |hash, byte| {
            hash.wrapping_mul(131).wrapping_add(u32::from(byte))
        });
        let &(light, dark) = PROJECT_TINTS.get(hash as usize % PROJECT_TINTS.len())?;
        let tint = rgb(if theme.appearance().is_light() {
            light
        } else {
            dark
        });
        let strength = if active { 0.85 } else { 0.85 * 0.56 };
        Some(Self {
            base,
            peak: base.blend(tint.alpha(strength).into()),
            origin: Cell::default(),
            title_center: Cell::default(),
        })
    }

    fn center(&self) -> Pixels {
        self.title_center
            .get()
            .map(|center| center - self.origin.get().x)
            .filter(|offset| *offset > px(0.))
            .unwrap_or(px(150.))
    }

    fn color_at(&self, position: Point<Pixels>) -> Hsla {
        let offset = position - self.origin.get();
        let center = self.center();
        let horizontal = if offset.x < center {
            offset.x / center
        } else {
            1. - (offset.x - center) / Self::REACH
        };
        let vertical = 1. - offset.y / Self::HEIGHT;
        self.base.blend(
            self.peak
                .opacity(horizontal.clamp(0., 1.) * vertical.clamp(0., 1.)),
        )
    }

    pub(super) fn render(self: Rc<Self>) -> impl IntoElement {
        // All three ramps share the workspace origin. The GPU dithers the stops,
        // and resizing the window never requires rasterizing a full-window image.
        canvas(
            |_, _, _| (),
            move |bounds, _, window, _| {
                self.origin.set(bounds.origin);
                let center = self.center();
                let peak = bounds.origin + point(center, px(0.));
                for (origin, width, start, end) in [
                    (bounds.origin, center, self.base, self.peak),
                    (peak, Self::REACH, self.peak, self.base),
                ] {
                    window.paint_quad(fill(
                        Bounds::new(origin, size(width, Self::HEIGHT)),
                        linear_gradient(
                            90.,
                            linear_color_stop(start, 0.),
                            linear_color_stop(end, 1.),
                        ),
                    ));
                }
                window.paint_quad(fill(
                    Bounds::new(bounds.origin, size(center + Self::REACH, Self::HEIGHT)),
                    linear_gradient(
                        180.,
                        linear_color_stop(self.base.alpha(0.), 0.),
                        linear_color_stop(self.base, 1.),
                    ),
                ));
            },
        )
        .absolute()
        .inset_0()
        .size_full()
    }
}

impl Workspace {
    pub(super) fn create_project_gradient(
        &self,
        window: &Window,
        cx: &App,
    ) -> Option<Rc<ProjectGradient>> {
        self.titlebar_item.as_ref()?;
        let root = self.visible_worktrees(cx).next()?;
        ProjectGradient::new(
            cx.theme(),
            root.read(cx).root_name_str(),
            window.is_window_active(),
        )
        .map(Rc::new)
    }

    /// The title bar shares the backdrop painted beneath the tool windows.
    pub fn has_project_gradient(&self) -> bool {
        self.project_gradient.is_some()
    }

    pub(super) fn frame_background(&self, cx: &App) -> Hsla {
        if self.has_project_gradient() {
            gpui::transparent_black()
        } else {
            cx.theme().colors().background
        }
    }

    /// Anchor the tint to the measured title after window controls and status badges.
    pub fn set_project_title_center(&self, center: Pixels) {
        if let Some(gradient) = &self.project_gradient {
            gradient.title_center.set(Some(center));
        }
    }
}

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
                .is_some_and(|dock| dock.group_visible(panel))
        });
        layout.targets(find, visible_agent)
    }

    pub(super) fn sync_dock_visibility_after_draw(
        &self,
        bounds_changed: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.is_agent_mode()
            || !self
                .all_docks()
                .iter()
                .any(|dock| dock.read(cx).is_grouped())
        {
            return;
        }
        let zoomed = self
            .zoomed_item()
            .and_then(|item| item.upgrade())
            .map(|item| item.entity_id());
        if !bounds_changed
            && !self
                .all_docks()
                .iter()
                .any(|dock| dock.read(cx).needs_group_activation(zoomed))
        {
            return;
        }
        // A group can still disappear during prepaint due to resizes or
        // maximization. Consult the completed focus tree before activating it.
        let owner = self.weak_handle();
        window.defer(cx, move |window, cx| {
            let Some(owner) = owner.upgrade() else { return };
            let workspace = owner.read(cx);
            if !workspace.owns_window_chrome() || workspace.is_agent_mode() {
                return;
            }
            let zoomed = workspace
                .zoomed_item()
                .and_then(|item| item.upgrade())
                .map(|item| item.entity_id());
            let docks = workspace.all_docks().map(Clone::clone);
            for dock in docks {
                if dock.read(cx).needs_group_activation(zoomed) {
                    dock.update(cx, |dock, cx| {
                        dock.sync_presented_groups(zoomed, window, cx)
                    });
                }
            }
            if bounds_changed {
                cx.notify(owner.entity_id());
            }
        });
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
                // Bounds can arrive during prepaint, after the dock children
                // were chosen. GPUI does not schedule a frame for a notify
                // during drawing. Rebuild the focus tree after that frame.
                cx.defer_in(window, |_, _, cx| cx.notify());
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
                            && target.is_none_or(|index| {
                                dock.group_open(index)
                                    && dock
                                        .panels()
                                        .enumerate()
                                        .all(|(other, _)| other == index || !dock.group_open(other))
                            })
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

pub(super) fn stripe_button_size(cx: &App) -> Rems {
    DynamicSpacing::Base24.rems(cx) + rems_from_px(4_f32)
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

    pub fn sidebar(
        &self,
        left: bool,
        navigation: Vec<AnyElement>,
        cx: &App,
    ) -> impl IntoElement + use<> {
        let (id, top, bottom) = if left {
            ("left-tool-windows", &self.left_top, &self.left_bottom)
        } else {
            ("right-tool-windows", &self.right_top, &self.right_bottom)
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
            .w(stripe_button_size(cx))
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
                    .child(bottom.clone()),
            )
    }
}

pub(super) fn tool_bar(
    panels: gpui::Entity<PanelButtons>,
    navigation: Vec<AnyElement>,
) -> impl IntoElement + use<> {
    v_flex()
        .id("tool-window-bar")
        .debug_selector(|| "tool-window-bar".into())
        .role(gpui::Role::Toolbar)
        .aria_label(ui::t("Tool Windows"))
        .tab_group()
        .flex_none()
        .w(tool_button_size())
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
}

// GPUI clips child views to a rectangular content mask. Paint only the four
// outside corners so cached editors and panels keep their own backgrounds.
pub(super) fn frame(
    sidebars: bool,
    gradient: Option<Rc<ProjectGradient>>,
    cx: &App,
) -> impl IntoElement {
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
                if let Some(gradient) = &gradient {
                    if let Some(path) = corners.build().log_err() {
                        window.paint_path(path, gradient.color_at(corner));
                    }
                    corners = gpui::PathBuilder::fill();
                }
            }
            if gradient.is_none()
                && let Some(path) = corners.build().log_err()
            {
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
    use super::{ProjectGradient, WorkbenchLayout::*};
    use gpui::{point, px};
    use ui::utils::calculate_contrast_ratio;

    fn luma_themes() -> anyhow::Result<theme::ThemeRegistry> {
        let registry = theme::ThemeRegistry::new(Box::new(()));
        theme_settings::load_user_theme(
            &registry,
            include_bytes!("../../../assets/themes/luma/luma.json"),
        )?;
        Ok(registry)
    }

    #[test]
    fn project_tint_follows_the_title_and_fades_back_to_the_frame() -> anyhow::Result<()> {
        let registry = luma_themes()?;
        let fallback = registry.get(theme::DEFAULT_DARK_THEME)?;
        assert!(ProjectGradient::new(&fallback, "inventory", true).is_none());
        for name in ["Luma Light", "Luma Dark"] {
            let theme = registry.get(name)?;
            let gradient = |active| {
                ProjectGradient::new(&theme, "inventory", active)
                    .ok_or_else(|| anyhow::anyhow!("missing {name} gradient"))
            };
            let active = gradient(true)?;
            let inactive = gradient(false)?;
            let origin = point(px(250.), px(10.));
            active.origin.set(origin);
            active.title_center.set(Some(px(370.)));
            let center = point(px(370.), origin.y);
            assert_ne!(active.peak, active.base);
            assert_eq!(active.color_at(origin), active.base);
            assert_eq!(active.color_at(center), active.peak);
            assert_eq!(
                active.color_at(center + point(px(600.), px(0.))),
                active.base
            );
            assert_eq!(
                active.color_at(center + point(px(0.), px(300.))),
                active.base
            );
            let halfway = active.base.blend(active.peak.opacity(0.5));
            assert_eq!(active.color_at(center - point(px(60.), px(0.))), halfway);
            assert_eq!(active.color_at(center + point(px(300.), px(0.))), halfway);
            assert_eq!(active.color_at(center + point(px(0.), px(150.))), halfway);
            assert!(
                calculate_contrast_ratio(inactive.peak, active.base)
                    < calculate_contrast_ratio(active.peak, active.base)
            );
            assert!(ProjectGradient::new(&theme, "", true).is_none());
            let mut custom = theme.as_ref().clone();
            custom.styles.colors.title_bar_background = gpui::red();
            assert!(ProjectGradient::new(&custom, "inventory", true).is_none());
        }
        Ok(())
    }

    #[test]
    fn luma_workbench_surfaces_and_text() -> anyhow::Result<()> {
        let registry = luma_themes()?;
        for (name, frame, surface) in [
            ("Luma Light", "#e9eaee", "#ffffff"),
            ("Luma Dark", "#26282c", "#191a1c"),
        ] {
            let theme = registry.get(name)?;
            let colors = theme.colors();
            for background in [
                colors.background,
                colors.title_bar_background,
                colors.title_bar_inactive_background,
                colors.status_bar_background,
            ] {
                assert_eq!(background, theme::try_parse_color(frame)?, "{name}");
            }
            for background in [
                colors.panel_background,
                colors.tab_bar_background,
                colors.tab_inactive_background,
                colors.toolbar_background,
                colors.editor_background,
                colors.editor_gutter_background,
                colors.terminal_background,
            ] {
                assert_eq!(background, theme::try_parse_color(surface)?, "{name}");
            }
            assert_ne!(colors.tab_active_background, colors.tab_bar_background);
            assert_ne!(colors.element_selected, colors.element_hover);
            for (foreground, background) in [
                (colors.text, colors.element_selected),
                (colors.text_accent, colors.element_selected),
                (colors.text_muted, colors.element_selected),
                (colors.editor_line_number, colors.editor_background),
                (colors.text_muted, colors.background),
                (colors.text_muted, colors.elevated_surface_background),
                (colors.text_accent, colors.panel_background),
                (
                    colors.editor_foreground,
                    colors.editor_active_line_background,
                ),
                (colors.editor_foreground, theme.players().local().selection),
                (theme.status().error, colors.panel_background),
                (theme.status().warning, colors.panel_background),
                (theme.status().success, colors.panel_background),
            ] {
                assert!(
                    calculate_contrast_ratio(foreground, background) >= 4.5,
                    "{name}: {foreground:?} on {background:?}"
                );
            }
            for capture in [
                "keyword", "function", "string", "number", "property", "comment",
            ] {
                let color = theme
                    .syntax()
                    .style_for_name(capture)
                    .and_then(|style| style.color)
                    .ok_or_else(|| anyhow::anyhow!("{name} missing {capture}"))?;
                assert!(
                    calculate_contrast_ratio(color, colors.editor_background) >= 4.5,
                    "{name}: {capture}"
                );
                if capture == "property" {
                    // The find bar takes focus, leaving the current match under a half-opacity selection.
                    let current_match = colors
                        .search_active_match_background
                        .blend(theme.players().local().selection.opacity(0.5));
                    for background in [colors.search_match_background, current_match] {
                        assert!(
                            calculate_contrast_ratio(color, background) >= 4.5,
                            "{name}: {capture} on {background:?}"
                        );
                    }
                }
            }
        }
        Ok(())
    }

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
