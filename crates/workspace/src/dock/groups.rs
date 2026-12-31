use super::*;
use crate::persistence::model::DockSplitData;

impl Dock {
    pub(super) fn named_index(&self, name: Option<&str>) -> Option<usize> {
        let name = name?;
        self.panel_entries
            .iter()
            .position(|entry| entry.panel.persistent_name() == name)
    }

    pub(super) fn group_indices(&self) -> [Option<usize>; 2] {
        match &self.split {
            None => [self.single_panel_index, None],
            Some(split) => [
                self.named_index(split.primary.as_deref())
                    .filter(|_| split.primary_open),
                self.named_index(split.secondary.as_deref())
                    .filter(|_| split.secondary_open),
            ],
        }
    }

    pub fn active_panel_index(&self) -> Option<usize> {
        let Some(split) = &self.split else {
            return self.single_panel_index;
        };
        let [primary, secondary] = self.group_indices();
        let preferred = if split.active_secondary {
            secondary
        } else {
            primary
        };
        if self.is_open {
            // Registration is asynchronous. Either ready group can accept
            // focus while the other panel is still being constructed.
            return preferred
                .filter(|&index| {
                    self.panel_entries
                        .get(index)
                        .is_some_and(|entry| entry.active)
                })
                .or_else(|| self.panel_entries.iter().position(|entry| entry.active));
        }
        self.named_index(split.selected_name())
            .or(primary)
            .or(secondary)
    }

    pub(crate) fn group_visible(&self, index: usize) -> bool {
        self.is_visible()
            && self
                .panel_entries
                .get(index)
                .is_some_and(|entry| entry.active)
            && (!self.split_collapsed() || self.active_panel_index() == Some(index))
    }

    pub(crate) fn group_open(&self, index: usize) -> bool {
        self.is_open
            && self
                .panel_entries
                .get(index)
                .is_some_and(|entry| entry.active)
    }

    pub(super) fn selected_index(&self) -> Option<usize> {
        match &self.split {
            Some(split) => self.named_index(split.selected_name()),
            None => self.single_panel_index,
        }
    }

    pub(super) fn sync_active_panels(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let indices = self.group_indices();
        for (index, entry) in self.panel_entries.iter_mut().enumerate() {
            entry.active =
                self.is_open && indices.contains(&Some(index)) && entry.panel.enabled(cx);
            // Opening a split records intent. set_active(true) can spawn a
            // shell, so wait for real bounds and the final zoom owner.
            if (!entry.active || self.split.is_none()) && entry.presented != entry.active {
                entry.presented = entry.active;
                entry.panel.set_active(entry.active, window, cx);
            }
        }
        if let Some(name) = self.pending_split_zoom.as_deref()
            && let Some(index) = self.named_index(Some(name))
            && self.group_open(index)
        {
            self.pending_split_zoom = None;
            if let Some(entry) = self.panel_entries.get(index) {
                entry.panel.set_zoomed(true, window, cx);
            }
        }
    }

    pub(crate) fn snapshot(&self, zoomed: bool) -> DockData {
        let active_panel = match &self.split {
            Some(split) => split.selected_name(),
            None => self.active_panel().map(|panel| panel.persistent_name()),
        };
        DockData {
            visible: self.is_open,
            active_panel: active_panel.map(str::to_owned),
            zoom: zoomed || self.pending_split_zoom.is_some(),
            split: self.split.clone(),
        }
    }

    pub(super) fn restore_groups(
        &mut self,
        state: DockData,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.restoration.discard_pending();
        self.pending_split_zoom = state.active_panel.filter(|_| state.visible && state.zoom);
        self.single_panel_index = None;
        self.split = state.split;
        self.is_open = state.visible;
        if matches!(self.restoration, DockRestoreState::Finished) {
            self.finish_groups(cx);
        }
        self.sync_active_panels(window, cx);
        cx.notify();
    }

    pub(super) fn select_panel(&mut self, index: usize) {
        let Some(entry) = self.panel_entries.get(index) else {
            return;
        };
        if let Some(split) = &mut self.split {
            split.select(entry.panel.persistent_name());
        } else {
            self.single_panel_index = Some(index);
        }
    }

    pub(super) fn focus_group(
        &mut self,
        id: EntityId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.split.is_none() || !self.is_visible() {
            return;
        }
        if let Some(index) = self
            .panel_entries
            .iter()
            .position(|entry| entry.panel.panel_id() == id)
            && self.group_visible(index)
            && self.selected_index() != Some(index)
        {
            self.pending_split_zoom = None;
            self.select_panel(index);
            self.layout_changed(window, cx);
        }
    }

    pub(super) fn layout_changed(&self, window: &mut Window, cx: &mut Context<Self>) {
        let workspace = self.workspace.clone();
        window.defer(cx, move |window, cx| {
            if let Some(workspace) = workspace.upgrade() {
                workspace.update(cx, |workspace, cx| {
                    workspace.serialize_workspace(window, cx)
                });
            }
        });
        cx.notify();
    }

    pub(crate) fn close_panel_at(
        &mut self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.group_open(index) {
            return;
        }
        let Some(entry) = self.panel_entries.get(index) else {
            return;
        };
        let name = entry.panel.persistent_name();
        let focused = entry
            .panel
            .panel_focus_handle(cx)
            .contains_focused(window, cx);
        if entry.panel.is_zoomed(window, cx) {
            entry.panel.set_zoomed(false, window, cx);
        }
        self.pending_split_zoom = None;
        if let Some(split) = &mut self.split {
            split.close(name);
            self.is_open = split.primary_open || split.secondary_open;
            self.sync_active_panels(window, cx);
        } else {
            self.set_open(false, window, cx);
        }
        if focused && let Some(next) = self.visible_panel() {
            next.activation_focus_handle(cx).focus(window, cx);
        }
        self.layout_changed(window, cx);
    }

    pub(super) fn detach_from_groups(
        &mut self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(entry) = self.panel_entries.get(index) else {
            return;
        };
        let name = entry.panel.persistent_name();
        if let Some(split) = &mut self.split {
            split.close(name);
            split.forget(name);
            self.is_open &= split.primary_open || split.secondary_open;
            if split.secondary_panels.is_empty() {
                let primary = split.primary.take();
                self.split = None;
                self.single_panel_index = self.named_index(primary.as_deref());
            }
            self.sync_active_panels(window, cx);
        }
    }
}

impl DockSplitData {
    pub(super) fn selected_name(&self) -> Option<&str> {
        if self.active_secondary {
            self.secondary.as_deref()
        } else {
            self.primary.as_deref()
        }
    }

    pub(super) fn is_secondary(&self, name: &str) -> bool {
        self.secondary_panels.iter().any(|panel| panel == name)
    }

    pub(super) fn select(&mut self, name: &str) {
        self.active_secondary = self.is_secondary(name);
        if self.active_secondary {
            self.secondary = Some(name.to_owned());
            self.secondary_open = true;
        } else {
            self.primary = Some(name.to_owned());
            self.primary_open = true;
        }
    }

    pub(super) fn close(&mut self, name: &str) {
        if self.primary.as_deref() == Some(name) {
            self.primary_open = false;
            self.active_secondary = self.secondary_open;
        }
        if self.secondary.as_deref() == Some(name) {
            self.secondary_open = false;
            self.active_secondary = !self.primary_open;
        }
    }

    pub(super) fn forget(&mut self, name: &str) {
        self.secondary_panels.retain(|panel| panel != name);
        if self.primary.as_deref() == Some(name) {
            self.primary = None;
        }
        if self.secondary.as_deref() == Some(name) {
            self.secondary = None;
        }
    }
}

#[derive(Clone, Copy)]
struct GroupDivider {
    dock: EntityId,
    panels: [EntityId; 2],
}

impl Render for GroupDivider {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        gpui::Empty
    }
}

impl Dock {
    pub(super) fn open_pair(&self) -> Option<[&PanelEntry; 2]> {
        let [Some(first), Some(second)] = self.group_indices() else {
            return None;
        };
        let first = self.panel_entries.get(first)?;
        let second = self.panel_entries.get(second)?;
        (first.active && second.active).then_some([first, second])
    }

    pub(crate) fn sizing_panel(&self, window: &Window, cx: &App) -> Option<&Arc<dyn PanelHandle>> {
        let Some(pair) = self.open_pair() else {
            return self.active_panel();
        };
        // Both groups share the outside edge. A focus change must not change
        // its position, even if the two tools have different default sizes.
        pair.into_iter()
            .max_by_key(|entry| {
                let state = entry.size_state;
                (
                    state.size.is_some() || state.flex.is_some(),
                    state
                        .size
                        .unwrap_or_else(|| entry.panel.default_size(window, cx)),
                    entry.panel.persistent_name(),
                )
            })
            .map(|entry| &entry.panel)
    }

    fn split_collapsed(&self) -> bool {
        // Reapplying a layout at the same size may not trigger a bounds event.
        self.is_grouped() && self.split_extent < self.split_minimum * 2.
    }

    fn group_min_fraction(&self) -> f32 {
        if self.split_extent <= px(0.) {
            return 0.1;
        }
        (self.split_minimum / self.split_extent).clamp(0.1, 0.5)
    }

    fn set_proportion(&mut self, requested: f32, window: &mut Window, cx: &mut Context<Self>) {
        if !self.resizable(cx)
            || self.split_collapsed()
            || self.open_pair().is_none()
            || !requested.is_finite()
        {
            return;
        }
        let minimum = self.group_min_fraction();
        let proportion = requested.clamp(minimum, 1. - minimum);
        if let Some(split) = &mut self.split
            && split.proportion != proportion
        {
            split.proportion = proportion;
            self.layout_changed(window, cx);
        }
    }

    fn nudge_divider(&mut self, direction: f32, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(split) = &self.split {
            let minimum = self.group_min_fraction();
            self.set_proportion(
                split.proportion.clamp(minimum, 1. - minimum) + direction * 0.05,
                window,
                cx,
            );
        }
    }

    fn render_divider(
        &self,
        divider: GroupDivider,
        fraction: f32,
        cx: &Context<Self>,
    ) -> impl IntoElement + use<> {
        use gpui::{AccessibleAction, KeyDownEvent, Orientation, Role, relative};
        let position = self.position;
        let horizontal = position == DockPosition::Bottom;
        let accent = cx.theme().colors().border_focused;
        let minimum = self.group_min_fraction() as f64 * 100.;
        let marker = div()
            .rounded_full()
            .bg(cx.theme().colors().border)
            .group_hover("dock-divider", move |style| style.bg(accent))
            .map(|marker| {
                if horizontal {
                    marker.w(px(1.)).h_full()
                } else {
                    marker.h(px(1.)).w_full()
                }
            });
        div()
            .id("dock-divider")
            .group("dock-divider")
            .debug_selector(move || format!("dock-{position:?}-divider"))
            .absolute()
            .flex()
            .items_center()
            .justify_center()
            .map(|this| {
                if horizontal {
                    this.left(relative(fraction))
                        .top_0()
                        .ml(-RESIZE_HITBOX / 2.)
                        .h_full()
                        .w(RESIZE_HITBOX)
                        .cursor_col_resize()
                } else {
                    this.top(relative(fraction))
                        .left_0()
                        .mt(-RESIZE_HITBOX / 2.)
                        .w_full()
                        .h(RESIZE_HITBOX)
                        .cursor_row_resize()
                }
            })
            .track_focus(&self.divider_focus)
            .tab_index(0isize)
            .role(Role::Splitter)
            .aria_label(ui::t("Resize tool window groups"))
            .aria_orientation(if horizontal {
                Orientation::Vertical
            } else {
                Orientation::Horizontal
            })
            .aria_min_numeric_value(minimum)
            .aria_max_numeric_value(100. - minimum)
            .aria_numeric_value(f64::from(fraction) * 100.)
            .aria_numeric_value_step(5.)
            .on_a11y_action(AccessibleAction::SetValue, {
                let set = cx.listener(|dock, value: &f64, window, cx| {
                    dock.set_proportion((*value / 100.) as f32, window, cx)
                });
                move |data, window, cx| {
                    if let Some(gpui::accesskit::ActionData::NumericValue(value)) = data {
                        set(value, window, cx);
                    }
                }
            })
            .on_a11y_action(AccessibleAction::Increment, {
                let increase =
                    cx.listener(|dock, _: &(), window, cx| dock.nudge_divider(1., window, cx));
                move |_, window, cx| increase(&(), window, cx)
            })
            .on_a11y_action(AccessibleAction::Decrement, {
                let decrease =
                    cx.listener(|dock, _: &(), window, cx| dock.nudge_divider(-1., window, cx));
                move |_, window, cx| decrease(&(), window, cx)
            })
            .on_action(cx.listener(|dock, _: &crate::Unfollow, window, cx| {
                if let Some(panel) = dock.visible_panel() {
                    panel.activation_focus_handle(cx).focus(window, cx);
                }
                cx.propagate();
            }))
            .on_action(cx.listener(|dock, _: &menu::Cancel, window, cx| {
                if let Some(panel) = dock.visible_panel() {
                    panel.activation_focus_handle(cx).focus(window, cx);
                }
            }))
            .on_key_down(cx.listener(move |dock, event: &KeyDownEvent, window, cx| {
                match (horizontal, event.keystroke.key.as_str()) {
                    (true, "left") | (false, "up") => dock.nudge_divider(-1., window, cx),
                    (true, "right") | (false, "down") => dock.nudge_divider(1., window, cx),
                    (_, "enter") => dock.set_proportion(0.5, window, cx),
                    (_, "escape") => {
                        if let Some(panel) = dock.visible_panel() {
                            panel.activation_focus_handle(cx).focus(window, cx)
                        }
                    }
                    _ => return,
                }
                cx.stop_propagation();
            }))
            .focus_visible(move |style| style.bg(accent.opacity(0.25)))
            .on_drag(divider, |divider, _, _, cx| {
                cx.stop_propagation();
                cx.new(|_| *divider)
            })
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|dock, event: &MouseDownEvent, window, cx| {
                    dock.divider_focus.focus(window, cx);
                    if event.click_count == 2 {
                        dock.set_proportion(0.5, window, cx);
                    }
                    cx.stop_propagation();
                }),
            )
            .occlude()
            .child(marker)
    }

    pub(super) fn render_contents(&self, selected: &PanelEntry, cx: &Context<Self>) -> AnyElement {
        let view = |entry: &PanelEntry| {
            entry
                .panel
                .to_any()
                .cached(StyleRefinement::default().v_flex().size_full())
        };
        let Some([primary, secondary]) = self.open_pair() else {
            return div().size_full().child(view(selected)).into_any_element();
        };
        let position = self.position;
        let horizontal = position == DockPosition::Bottom;
        let minimum = self.group_min_fraction();
        let fraction = self
            .split
            .as_ref()
            .map_or(0.5, |split| split.proportion)
            .clamp(minimum, 1. - minimum);
        let divider = GroupDivider {
            dock: cx.entity_id(),
            panels: [primary.panel.panel_id(), secondary.panel.panel_id()],
        };
        let handle = cx.weak_entity();
        let mut content = div()
            .id("dock-group-content")
            .relative()
            .flex()
            .size_full()
            .min_h_0()
            .min_w_0()
            .overflow_hidden()
            .map(|this| {
                if horizontal {
                    this.flex_row()
                } else {
                    this.flex_col()
                }
            })
            .child(
                gpui::canvas(
                    move |bounds, window, cx| {
                        let extent = if horizontal {
                            bounds.size.width
                        } else {
                            bounds.size.height
                        };
                        // A toolbar needs horizontal room for its commands.
                        // A vertical group also needs a filter, footer and three rows.
                        let minimum = if horizontal {
                            px(216.).max(window.rem_size() * 15.)
                        } else {
                            px(150.).max(window.rem_size() * 10.5)
                        };
                        if let Some(dock) = handle.upgrade()
                            && extent > px(0.)
                            && (dock.read(cx).split_extent != extent
                                || dock.read(cx).split_minimum != minimum)
                        {
                            // Record visibility before deferred activation. GPUI
                            // coalesces a notify during prepaint with this frame.
                            dock.update(cx, |dock, _| {
                                dock.split_extent = extent;
                                dock.split_minimum = minimum;
                            });
                            window.defer(cx, move |window, cx| {
                                dock.update(cx, |dock, cx| {
                                    if dock.split_collapsed()
                                        && dock.divider_focus.is_focused(window)
                                        && let Some(panel) = dock.visible_panel()
                                    {
                                        panel.activation_focus_handle(cx).focus(window, cx);
                                    }
                                    cx.notify();
                                });
                            });
                        }
                    },
                    |_, _, _, _| {},
                )
                .absolute()
                .size_full(),
            );
        if self.split_collapsed() {
            return content.child(view(selected)).into_any_element();
        }
        let region = |entry: &PanelEntry| {
            let dock = cx.weak_entity();
            let id = entry.panel.panel_id();
            let focus = entry.panel.panel_focus_handle(cx);
            let fallback = entry.panel.activation_focus_handle(cx);
            div()
                .min_w_0()
                .min_h_0()
                .overflow_hidden()
                .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                    // Empty space in the clicked group should not focus the
                    // last active sibling via the dock's parent focus handle.
                    if !window.default_prevented() && fallback.is_rendered(window) {
                        fallback.focus(window, cx);
                        window.prevent_default();
                    }
                })
                .capture_any_mouse_up(move |event, window, cx| {
                    if event.button != MouseButton::Left {
                        return;
                    }
                    // An initial click can focus a child before the native
                    // window activates. GPUI omits focus-in for that frame.
                    let dock = dock.clone();
                    let focus = focus.clone();
                    window.defer(cx, move |window, cx| {
                        if let Some(dock) = dock.upgrade()
                            && focus.contains_focused(window, cx)
                            && dock.read(cx).workspace.upgrade().is_some_and(|owner| {
                                let owner = owner.read(cx);
                                owner.owns_window_chrome() && !owner.is_agent_mode()
                            })
                        {
                            dock.update(cx, |dock, cx| dock.focus_group(id, window, cx));
                        }
                    });
                })
        };
        content = content
            .child(
                region(primary)
                    .debug_selector(move || format!("dock-{position:?}-primary"))
                    .flex_none()
                    .map(|this| {
                        if horizontal {
                            this.w(gpui::relative(fraction)).h_full()
                        } else {
                            this.h(gpui::relative(fraction)).w_full()
                        }
                    })
                    .child(view(primary)),
            )
            .child(
                region(secondary)
                    .debug_selector(move || format!("dock-{position:?}-secondary"))
                    .flex_1()
                    .map(|this| {
                        if horizontal {
                            this.h_full()
                        } else {
                            this.w_full()
                        }
                    })
                    .child(view(secondary)),
            );
        if self.resizable(cx) {
            content = content
                .on_drag_move(cx.listener(
                    move |dock, event: &gpui::DragMoveEvent<GroupDivider>, window, cx| {
                        let Some(drag) = event.dragged_item().downcast_ref::<GroupDivider>() else {
                            return;
                        };
                        if drag.dock != cx.entity_id()
                            || dock
                                .open_pair()
                                .map(|entries| entries.map(|entry| entry.panel.panel_id()))
                                != Some(drag.panels)
                        {
                            return;
                        }
                        let bounds = event.bounds;
                        let ratio = if horizontal {
                            (event.event.position.x - bounds.left()) / bounds.size.width
                        } else {
                            (event.event.position.y - bounds.top()) / bounds.size.height
                        };
                        dock.set_proportion(ratio, window, cx);
                    },
                ))
                .child(self.render_divider(divider, fraction, cx));
        }
        content.into_any_element()
    }
}

#[derive(Clone, Copy)]
enum GroupAction {
    Place { secondary: bool },
    Swap,
    Merge,
}

impl Dock {
    fn apply_group_action(
        &mut self,
        id: EntityId,
        action: GroupAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(index) = self
            .panel_entries
            .iter()
            .position(|entry| entry.panel.panel_id() == id && entry.panel.enabled(cx))
        else {
            return;
        };
        let Some(panel) = self
            .panel_entries
            .get(index)
            .map(|entry| entry.panel.clone())
        else {
            return;
        };
        let name = panel.persistent_name();
        match action {
            GroupAction::Place { secondary } => {
                if self
                    .split
                    .as_ref()
                    .is_some_and(|split| split.is_secondary(name))
                    == secondary
                {
                    return;
                }
                let primary = self
                    .active_panel()
                    .map(|panel| panel.persistent_name().to_owned());
                let mut split = self.split.take().unwrap_or(DockSplitData {
                    secondary_panels: Vec::new(),
                    primary,
                    secondary: None,
                    primary_open: self.is_open,
                    secondary_open: false,
                    active_secondary: false,
                    proportion: 0.5,
                });
                split.close(name);
                split.forget(name);
                if secondary {
                    split.secondary_panels.push(name.to_owned());
                }
                if !self.is_open {
                    split.primary_open = false;
                    split.secondary_open = false;
                }
                split.select(name);
                if split.secondary_panels.is_empty() {
                    self.single_panel_index = Some(index);
                } else {
                    self.single_panel_index = None;
                    self.split = Some(split);
                }
                self.is_open = true;
            }
            GroupAction::Swap => {
                if self.open_pair().is_none() {
                    return;
                }
                let Some(split) = self.split.as_mut() else {
                    return;
                };
                split.secondary_panels = self
                    .panel_entries
                    .iter()
                    .map(|entry| entry.panel.persistent_name())
                    .filter(|entry| !split.is_secondary(entry))
                    .map(str::to_owned)
                    .collect();
                std::mem::swap(&mut split.primary, &mut split.secondary);
                std::mem::swap(&mut split.primary_open, &mut split.secondary_open);
                split.active_secondary = !split.active_secondary;
                split.proportion = 1. - split.proportion;
            }
            GroupAction::Merge => {
                if self.split.take().is_none() {
                    return;
                }
                self.single_panel_index = Some(index);
                self.is_open = true;
            }
        }
        self.pending_split_zoom = None;
        self.restoration.discard_pending();
        self.set_hidden_for_width(false, cx);
        self.zoom_out(window, cx);
        self.sync_active_panels(window, cx);
        self.layout_changed(window, cx);
        if let Some(panel) = self.visible_panel() {
            panel.activation_focus_handle(cx).focus(window, cx);
        }
    }

    pub(super) fn group_menu(
        mut menu: ContextMenu,
        dock: &Entity<Dock>,
        id: EntityId,
        cx: &App,
    ) -> ContextMenu {
        let state = dock.read(cx);
        let Some(panel) = state.panel_for_id(id) else {
            return menu;
        };
        let Some(workspace) = state.workspace.upgrade() else {
            return menu;
        };
        if workspace.read(cx).is_agent_mode() || !panel.enabled(cx) {
            return menu;
        }
        if state.split.is_none()
            && !state
                .panels()
                .any(|other| other.panel_id() != id && other.enabled(cx))
        {
            return menu;
        }
        let side = state.position != DockPosition::Bottom;
        let secondary = !state
            .split
            .as_ref()
            .is_some_and(|split| split.is_secondary(panel.persistent_name()));
        let (label, icon) = match (side, secondary) {
            (true, true) => (ui::t("Move to Lower Group"), ui::IconName::ArrowDown),
            (true, false) => (ui::t("Move to Upper Group"), ui::IconName::ArrowUp),
            (false, true) => (ui::t("Move to Right Group"), ui::IconName::ArrowRight),
            (false, false) => (ui::t("Move to Left Group"), ui::IconName::ArrowLeft),
        };
        let command = |label: &'static str, icon, action| {
            let handle = dock.downgrade();
            let workspace = workspace.downgrade();
            ui::ContextMenuEntry::new(label)
                .icon(icon)
                .handler(move |window, cx| {
                    let (Some(handle), Some(workspace)) = (handle.upgrade(), workspace.upgrade())
                    else {
                        return;
                    };
                    let owner = workspace.read(cx);
                    if !owner.owns_window_chrome()
                        || owner.is_agent_mode()
                        || owner.dock_at_position(handle.read(cx).position()) != &handle
                    {
                        return;
                    }
                    handle.update(cx, |dock, cx| {
                        dock.apply_group_action(id, action, window, cx)
                    });
                })
        };
        menu = menu.item(command(label, icon, GroupAction::Place { secondary }));
        if state.open_pair().is_some()
            && state
                .panel_entries
                .iter()
                .any(|entry| entry.panel.panel_id() == id && entry.active)
        {
            menu = menu.item(command(
                ui::t("Swap Tool Window Groups"),
                ui::IconName::ArrowRightLeft,
                GroupAction::Swap,
            ));
            menu = menu.item(command(
                ui::t("Merge Tool Window Groups"),
                ui::IconName::ThisWindow,
                GroupAction::Merge,
            ));
        }
        menu
    }
}

impl Dock {
    pub(crate) fn is_grouped(&self) -> bool {
        self.split.is_some()
    }

    pub(crate) fn visible_groups(&self) -> impl Iterator<Item = &Arc<dyn PanelHandle>> {
        self.group_indices()
            .into_iter()
            .flatten()
            .filter(|index| self.group_visible(*index))
            .filter_map(|index| self.panel_entries.get(index).map(|entry| &entry.panel))
    }

    pub(crate) fn neighbor_group(
        &self,
        direction: crate::SplitDirection,
    ) -> Option<&Arc<dyn PanelHandle>> {
        use crate::SplitDirection::*;
        let [Some(primary), Some(secondary)] = self.group_indices() else {
            return None;
        };
        if !self.group_visible(primary) || !self.group_visible(secondary) {
            return None;
        }
        let forward = match (self.position, direction) {
            (DockPosition::Bottom, Right) | (DockPosition::Left | DockPosition::Right, Down) => {
                true
            }
            (DockPosition::Bottom, Left) | (DockPosition::Left | DockPosition::Right, Up) => false,
            _ => return None,
        };
        let (origin, target) = if forward {
            (primary, secondary)
        } else {
            (secondary, primary)
        };
        if self.active_panel_index() != Some(origin) {
            return None;
        }
        self.panel_entries.get(target).map(|entry| &entry.panel)
    }

    pub(super) fn finish_groups(&mut self, cx: &App) {
        let Some(mut split) = self.split.take() else {
            return;
        };
        let registered = |name: &str| {
            self.panel_entries
                .iter()
                .any(|entry| entry.panel.persistent_name() == name && entry.panel.enabled(cx))
        };
        if self
            .pending_split_zoom
            .as_deref()
            .is_some_and(|name| !registered(name))
        {
            self.pending_split_zoom = None;
        }
        split.secondary_panels.retain(|name| registered(name));
        if split
            .primary
            .as_deref()
            .is_none_or(|name| !registered(name))
        {
            split.primary = None;
            split.primary_open = false;
        }
        if split
            .secondary
            .as_deref()
            .is_none_or(|name| !registered(name))
        {
            split.secondary = None;
            split.secondary_open = false;
        }
        if split.primary_open != split.secondary_open {
            split.active_secondary = split.secondary_open;
        }
        self.is_open &= split.primary_open || split.secondary_open;
        if split.secondary_panels.is_empty() {
            self.single_panel_index = self.named_index(split.primary.as_deref());
        } else {
            self.split = Some(split);
        }
    }
}

impl Dock {
    pub(crate) fn needs_group_activation(&self, zoomed: Option<EntityId>) -> bool {
        self.is_grouped()
            && self.panel_entries.iter().enumerate().any(|(index, entry)| {
                let visible = self.group_visible(index)
                    && zoomed.is_none_or(|id| id == entry.panel.panel_id());
                entry.presented != visible
            })
    }

    pub(crate) fn sync_presented_groups(
        &mut self,
        zoomed: Option<EntityId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.is_grouped() {
            return;
        }
        let visible = self.is_visible();
        let selected = self.active_panel_index();
        let collapsed = self.split_collapsed();
        for (index, entry) in self.panel_entries.iter_mut().enumerate() {
            let presented = visible
                && entry.active
                && (!collapsed || selected == Some(index))
                && zoomed.is_none_or(|id| id == entry.panel.panel_id())
                && entry.panel.panel_focus_handle(cx).is_rendered(window);
            if presented != entry.presented {
                entry.presented = presented;
                entry.panel.set_active(presented, window, cx);
            }
        }
    }

    pub(crate) fn panel_is_visible(&self, id: EntityId) -> bool {
        self.visible_groups().any(|panel| panel.panel_id() == id)
    }
}
