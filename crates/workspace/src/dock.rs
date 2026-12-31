mod groups;

use crate::focus_follows_mouse::FocusFollowsMouse as _;
use crate::pane_group::PaneGroup;
use crate::persistence::model::{DockData, DockSplitData};
use crate::status_bar::HideStatusItem;
use crate::{DraggedDock, Event, ModalLayer, Pane, WorkspaceSettings};
use crate::{Workspace, status_bar::StatusItemView};
use anyhow::Context as _;
use client::proto;
use db::kvp::KeyValueStore;

use gpui::{
    Action, Anchor, Animation, AnimationExt, AnyView, App, Axis, Context, Entity, EntityId,
    EventEmitter, FocusHandle, Focusable, IntoElement, KeyContext, MouseButton, MouseDownEvent,
    MouseUpEvent, ParentElement, Render, RenderOnce as _, SharedString, StyleRefinement, Styled,
    Subscription, WeakEntity, Window, deferred, div, px,
};
use serde::{Deserialize, Serialize};
use settings::{
    Settings, SettingsStore, TerminalDockPosition, ToolWindowButton, ToolWindowPosition,
};
use std::sync::Arc;
use ui::{
    CommonAnimationExt as _, ContextMenu, CountBadge, Divider, DividerColor, Tooltip, prelude::*,
    right_click_menu,
};
use util::ResultExt as _;

pub(crate) const RESIZE_HANDLE_SIZE: Pixels = px(6.);
pub(super) const DOCK_GAP: Pixels = px(2.);
pub(super) const SIDE_GAP: Pixels = px(3.);
const RESIZE_HITBOX: Pixels = px(10.);

#[derive(Clone, Copy)]
pub enum PanelEvent {
    ZoomIn,
    ZoomOut,
    Activate,
    Close,
}

pub use proto::PanelId;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PanelActivity {
    #[default]
    Idle,
    Running,
    Completed,
    Incomplete,
    Unknown,
    Failed,
    Stopped,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PanelCount {
    Changes(usize),
    Terminals(usize),
    Issues(usize),
}

/// A terminal can ring during a task and a scan can fail with earlier results
/// still available. Keep those signals independent of the visible badge.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PanelStatus {
    pub activity: PanelActivity,
    pub count: Option<PanelCount>,
    pub unread: bool,
}

impl PanelActivity {
    fn label(self) -> Option<&'static str> {
        Some(match self {
            Self::Idle => return None,
            Self::Running => ui::t("Running"),
            Self::Completed => ui::t("Completed"),
            Self::Incomplete => ui::t("Partial results"),
            Self::Unknown => ui::t("Exit status unknown"),
            Self::Failed => ui::t("Failed"),
            Self::Stopped => ui::t("Stopped"),
        })
    }

    fn marker(self, cx: &App) -> Option<impl IntoElement + use<>> {
        let (icon, color) = match self {
            Self::Idle => return None,
            Self::Running if cx.reduce_motion() => (IconName::Clock, Color::Accent),
            Self::Running => (IconName::LoadCircle, Color::Accent),
            Self::Completed => (IconName::Check, Color::Success),
            Self::Incomplete => (IconName::Warning, Color::Warning),
            Self::Unknown => (IconName::CircleHelp, Color::Muted),
            Self::Failed => (IconName::Close, Color::Error),
            Self::Stopped => (IconName::Stop, Color::Muted),
        };
        let fill = color.color(cx);
        let glyph = Icon::new(icon)
            .size(IconSize::Custom(rems_from_px(10_f32)))
            .color(Color::Custom(ui::utils::icon_on_accent(fill)))
            .when(self == Self::Running && !cx.reduce_motion(), |icon| {
                icon.with_rotate_animation(1)
            });
        Some(
            h_flex()
                .absolute()
                .bottom_neg_0p5()
                .right_neg_0p5()
                .size_3p5()
                .justify_center()
                .rounded_full()
                .border_1()
                .border_color(cx.theme().colors().panel_background)
                .bg(fill)
                .child(glyph),
        )
    }
}

impl PanelCount {
    fn details(self) -> (&'static str, usize) {
        match self {
            Self::Changes(count) => (ui::t("Changes"), count),
            Self::Terminals(count) => (ui::t("Open terminals"), count),
            Self::Issues(count) => (ui::t("Problems"), count),
        }
    }
}

impl PanelStatus {
    fn visible_activity(self) -> PanelActivity {
        // A successful scan with findings is not an all-clear. The issue
        // count takes precedence, but the tooltip still reports completion.
        if self.activity == PanelActivity::Completed
            && matches!(self.count, Some(PanelCount::Issues(_)))
        {
            PanelActivity::Idle
        } else {
            self.activity
        }
    }

    fn description(self) -> Option<SharedString> {
        let count = self.count.map(|count| {
            let (label, value) = count.details();
            format!("{label} {value}")
        });
        let mut parts = [
            self.activity.label(),
            self.unread.then(|| ui::t("Unread terminal bell")),
            count.as_deref(),
        ]
        .into_iter()
        .flatten();
        let mut description = parts.next()?.to_owned();
        for part in parts {
            description.push_str(" · ");
            description.push_str(part);
        }
        Some(description.into())
    }

    // Keep the overlays out of flex layout so changing status cannot move the icon.
    fn decorate<T: ParentElement>(self, button: T, cx: &App) -> T {
        button
            .children(self.count.map(|count| {
                let badge = CountBadge::new(count.details().1);
                if matches!(count, PanelCount::Issues(_)) {
                    badge.tint(Color::Warning)
                } else {
                    badge
                }
            }))
            .children(self.visible_activity().marker(cx))
            .children(self.unread.then(|| {
                div()
                    .absolute()
                    .top_0()
                    .left_0()
                    .size_2()
                    .rounded_full()
                    .border_1()
                    .border_color(cx.theme().colors().panel_background)
                    .bg(cx.theme().colors().icon_accent)
            }))
    }
}

pub trait Panel: Focusable + EventEmitter<PanelEvent> + Render + Sized {
    /// Panels with live item views opt in even when collapsed. Returning an
    /// error keeps the original window intact during a pending operation.
    fn validate_window_restore(&self, _id: crate::WorkspaceId, _cx: &App) -> anyhow::Result<()> {
        Ok(())
    }

    fn window_panes(&self, _cx: &App) -> anyhow::Result<Option<(PaneGroup, Entity<Pane>)>> {
        Ok(None)
    }

    fn create_window_pane(
        &mut self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> anyhow::Result<Entity<Pane>> {
        anyhow::bail!("This panel cannot recreate a split")
    }

    fn set_window_panes(
        &mut self,
        _center: PaneGroup,
        _active: Entity<Pane>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> anyhow::Result<()> {
        anyhow::bail!("This panel cannot restore its tabs")
    }

    fn window_binding_changed(
        &mut self,
        _attached: bool,
        _previous: Option<Entity<Self>>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) {
    }

    fn persistent_name() -> &'static str;
    fn panel_key() -> &'static str;
    /// The `Focusable::focus_handle` root identifies the panel's subtree for containment checks
    /// and must be tracked by the panel's root element. This method returns the handle that should
    /// receive focus when the panel is activated, such as a filter, commit, or message editor; it
    /// must be a focus-tree descendant of the root or containment checks such as Zen-mode auto-close
    /// and toggle-focus will misbehave.
    fn activation_focus_handle(&self, cx: &App) -> FocusHandle {
        self.focus_handle(cx)
    }
    fn position(&self, window: &Window, cx: &App) -> DockPosition;
    fn position_is_valid(&self, position: DockPosition) -> bool;
    fn set_position(&mut self, position: DockPosition, window: &mut Window, cx: &mut Context<Self>);
    fn default_size(&self, window: &Window, cx: &App) -> Pixels;
    fn min_size(&self, _window: &Window, _cx: &App) -> Option<Pixels> {
        None
    }
    fn initial_size_state(&self, _window: &Window, _cx: &App) -> PanelSizeState {
        PanelSizeState::default()
    }
    fn size_state_changed(&mut self, _window: &mut Window, _cx: &mut Context<Self>) {}
    fn supports_flexible_size(&self) -> bool {
        false
    }
    fn has_flexible_size(&self, _window: &Window, _cx: &App) -> bool {
        false
    }
    fn set_flexible_size(
        &mut self,
        _flexible: bool,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) {
    }
    fn icon(&self, window: &Window, cx: &App) -> Option<ui::IconName>;
    fn icon_tooltip(&self, window: &Window, cx: &App) -> Option<&'static str>;
    fn toggle_action(&self) -> Box<dyn Action>;
    fn button_status(&self, _cx: &App) -> PanelStatus {
        PanelStatus::default()
    }
    fn is_zoomed(&self, _window: &Window, _cx: &App) -> bool {
        false
    }
    fn starts_open(&self, _window: &Window, _cx: &App) -> bool {
        false
    }
    fn set_zoomed(&mut self, _zoomed: bool, _window: &mut Window, _cx: &mut Context<Self>) {}
    fn set_active(&mut self, _active: bool, _window: &mut Window, _cx: &mut Context<Self>) {}
    /// Unlike activating a dock, switching layouts must not start a terminal.
    fn set_agent_workspace_active(
        &mut self,
        _active: bool,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) {
    }
    fn pane(&self) -> Option<Entity<Pane>> {
        None
    }
    fn remote_id() -> Option<proto::PanelId> {
        None
    }
    fn activation_priority(&self) -> u32;
    fn enabled(&self, _cx: &App) -> bool {
        true
    }
    /// Returns metadata describing how to hide this panel's button from the
    /// status bar by writing to user settings. Implementors should return
    /// `None` if the panel button cannot be hidden through settings.
    fn hide_button_setting(&self, _: &App) -> Option<HideStatusItem> {
        None
    }
}

pub trait PanelHandle: Send + Sync {
    fn validate_window_restore(&self, id: crate::WorkspaceId, cx: &App) -> anyhow::Result<()>;
    fn window_panes(&self, cx: &App) -> anyhow::Result<Option<(PaneGroup, Entity<Pane>)>>;
    fn create_window_pane(&self, window: &mut Window, cx: &mut App)
    -> anyhow::Result<Entity<Pane>>;
    fn set_window_panes(
        &self,
        center: PaneGroup,
        active: Entity<Pane>,
        window: &mut Window,
        cx: &mut App,
    ) -> anyhow::Result<()>;
    fn window_binding_changed(
        &self,
        attached: bool,
        previous: Option<&Entity<Workspace>>,
        window: &mut Window,
        cx: &mut App,
    );
    fn panel_id(&self) -> EntityId;
    fn persistent_name(&self) -> &'static str;
    fn panel_key(&self) -> &'static str;
    fn position(&self, window: &Window, cx: &App) -> DockPosition;
    fn position_is_valid(&self, position: DockPosition, cx: &App) -> bool;
    fn set_position(&self, position: DockPosition, window: &mut Window, cx: &mut App);
    fn is_zoomed(&self, window: &Window, cx: &App) -> bool;
    fn set_zoomed(&self, zoomed: bool, window: &mut Window, cx: &mut App);
    fn set_active(&self, active: bool, window: &mut Window, cx: &mut App);
    fn set_agent_workspace_active(&self, active: bool, window: &mut Window, cx: &mut App);
    fn remote_id(&self) -> Option<proto::PanelId>;
    fn pane(&self, cx: &App) -> Option<Entity<Pane>>;
    fn default_size(&self, window: &Window, cx: &App) -> Pixels;
    fn min_size(&self, window: &Window, cx: &App) -> Option<Pixels>;
    fn initial_size_state(&self, window: &Window, cx: &App) -> PanelSizeState;
    fn size_state_changed(&self, window: &mut Window, cx: &mut App);
    fn supports_flexible_size(&self, cx: &App) -> bool;
    fn has_flexible_size(&self, window: &Window, cx: &App) -> bool;
    fn set_flexible_size(&self, flexible: bool, window: &mut Window, cx: &mut App);
    fn icon(&self, window: &Window, cx: &App) -> Option<ui::IconName>;
    fn icon_tooltip(&self, window: &Window, cx: &App) -> Option<&'static str>;
    fn toggle_action(&self, window: &Window, cx: &App) -> Box<dyn Action>;
    fn button_status(&self, cx: &App) -> PanelStatus;
    fn panel_focus_handle(&self, cx: &App) -> FocusHandle;
    /// See `Panel::activation_focus_handle`.
    fn activation_focus_handle(&self, cx: &App) -> FocusHandle;
    fn to_any(&self) -> AnyView;
    fn activation_priority(&self, cx: &App) -> u32;
    fn enabled(&self, cx: &App) -> bool;
    fn hide_button_setting(&self, cx: &App) -> Option<HideStatusItem>;
    fn move_to_next_position(&self, window: &mut Window, cx: &mut App) {
        let current_position = self.position(window, cx);
        let next_position = [
            DockPosition::Left,
            DockPosition::Bottom,
            DockPosition::Right,
        ]
        .into_iter()
        .filter(|position| self.position_is_valid(*position, cx))
        .skip_while(|valid_position| *valid_position != current_position)
        .nth(1)
        .unwrap_or(DockPosition::Left);

        self.set_position(next_position, window, cx);
    }
}

impl<T> PanelHandle for Entity<T>
where
    T: Panel,
{
    fn validate_window_restore(&self, id: crate::WorkspaceId, cx: &App) -> anyhow::Result<()> {
        self.read(cx).validate_window_restore(id, cx)
    }

    fn window_panes(&self, cx: &App) -> anyhow::Result<Option<(PaneGroup, Entity<Pane>)>> {
        self.read(cx).window_panes(cx)
    }

    fn create_window_pane(
        &self,
        window: &mut Window,
        cx: &mut App,
    ) -> anyhow::Result<Entity<Pane>> {
        self.update(cx, |panel, cx| panel.create_window_pane(window, cx))
    }

    fn set_window_panes(
        &self,
        center: PaneGroup,
        active: Entity<Pane>,
        window: &mut Window,
        cx: &mut App,
    ) -> anyhow::Result<()> {
        self.update(cx, |panel, cx| {
            panel.set_window_panes(center, active, window, cx)
        })
    }

    fn window_binding_changed(
        &self,
        attached: bool,
        previous: Option<&Entity<Workspace>>,
        window: &mut Window,
        cx: &mut App,
    ) {
        let previous = previous.and_then(|previous| previous.read(cx).panel::<T>(cx));
        self.update(cx, |panel, cx| {
            panel.window_binding_changed(attached, previous, window, cx)
        })
    }

    fn panel_id(&self) -> EntityId {
        Entity::entity_id(self)
    }

    fn persistent_name(&self) -> &'static str {
        T::persistent_name()
    }

    fn panel_key(&self) -> &'static str {
        T::panel_key()
    }

    fn position(&self, window: &Window, cx: &App) -> DockPosition {
        self.read(cx).position(window, cx)
    }

    fn position_is_valid(&self, position: DockPosition, cx: &App) -> bool {
        self.read(cx).position_is_valid(position)
    }

    fn set_position(&self, position: DockPosition, window: &mut Window, cx: &mut App) {
        self.update(cx, |this, cx| this.set_position(position, window, cx))
    }

    fn is_zoomed(&self, window: &Window, cx: &App) -> bool {
        self.read(cx).is_zoomed(window, cx)
    }

    fn set_zoomed(&self, zoomed: bool, window: &mut Window, cx: &mut App) {
        self.update(cx, |this, cx| this.set_zoomed(zoomed, window, cx))
    }

    fn set_active(&self, active: bool, window: &mut Window, cx: &mut App) {
        self.update(cx, |this, cx| this.set_active(active, window, cx))
    }

    fn set_agent_workspace_active(&self, active: bool, window: &mut Window, cx: &mut App) {
        self.update(cx, |this, cx| {
            this.set_agent_workspace_active(active, window, cx)
        })
    }

    fn pane(&self, cx: &App) -> Option<Entity<Pane>> {
        self.read(cx).pane()
    }

    fn remote_id(&self) -> Option<PanelId> {
        T::remote_id()
    }

    fn default_size(&self, window: &Window, cx: &App) -> Pixels {
        self.read(cx).default_size(window, cx)
    }

    fn min_size(&self, window: &Window, cx: &App) -> Option<Pixels> {
        self.read(cx).min_size(window, cx)
    }

    fn initial_size_state(&self, window: &Window, cx: &App) -> PanelSizeState {
        self.read(cx).initial_size_state(window, cx)
    }

    fn size_state_changed(&self, window: &mut Window, cx: &mut App) {
        self.update(cx, |this, cx| this.size_state_changed(window, cx))
    }

    fn supports_flexible_size(&self, cx: &App) -> bool {
        self.read(cx).supports_flexible_size()
    }

    fn has_flexible_size(&self, window: &Window, cx: &App) -> bool {
        self.read(cx).has_flexible_size(window, cx)
    }

    fn set_flexible_size(&self, flexible: bool, window: &mut Window, cx: &mut App) {
        self.update(cx, |this, cx| this.set_flexible_size(flexible, window, cx))
    }

    fn icon(&self, window: &Window, cx: &App) -> Option<ui::IconName> {
        self.read(cx).icon(window, cx)
    }

    fn icon_tooltip(&self, window: &Window, cx: &App) -> Option<&'static str> {
        self.read(cx).icon_tooltip(window, cx)
    }

    fn toggle_action(&self, _: &Window, cx: &App) -> Box<dyn Action> {
        self.read(cx).toggle_action()
    }

    fn button_status(&self, cx: &App) -> PanelStatus {
        self.read(cx).button_status(cx)
    }

    fn to_any(&self) -> AnyView {
        self.clone().into()
    }

    fn panel_focus_handle(&self, cx: &App) -> FocusHandle {
        self.read(cx).focus_handle(cx)
    }

    fn activation_focus_handle(&self, cx: &App) -> FocusHandle {
        self.read(cx).activation_focus_handle(cx)
    }

    fn activation_priority(&self, cx: &App) -> u32 {
        self.read(cx).activation_priority()
    }

    fn enabled(&self, cx: &App) -> bool {
        self.read(cx).enabled(cx)
    }

    fn hide_button_setting(&self, cx: &App) -> Option<HideStatusItem> {
        self.read(cx).hide_button_setting(cx)
    }
}

impl From<&dyn PanelHandle> for AnyView {
    fn from(val: &dyn PanelHandle) -> Self {
        val.to_any()
    }
}

/// A container with a fixed [`DockPosition`] adjacent to a certain widown edge.
/// Can contain multiple panels and show/hide itself with all contents.
pub struct Dock {
    position: DockPosition,
    panel_entries: Vec<PanelEntry>,
    workspace: WeakEntity<Workspace>,
    is_open: bool,
    // A viewport constraint must not be serialized as the user closing the panel.
    hidden_for_width: bool,
    single_panel_index: Option<usize>,
    split: Option<DockSplitData>,
    split_extent: Pixels,
    split_minimum: Pixels,
    divider_focus: FocusHandle,
    pending_split_zoom: Option<String>,
    focus_handle: FocusHandle,
    restoration: DockRestoreState,
    zoom_layer_open: bool,
    modal_layer: Entity<ModalLayer>,
    _subscriptions: [Subscription; 2],
}

enum DockRestoreState {
    Restoring { pending: Option<DockData> },
    Finished,
}

impl DockRestoreState {
    fn pending(&self) -> Option<&DockData> {
        match self {
            Self::Restoring { pending } => pending.as_ref(),
            Self::Finished => None,
        }
    }

    fn discard_pending(&mut self) {
        if let Self::Restoring { pending } = self {
            *pending = None;
        }
    }
}

impl Focusable for Dock {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum DockPosition {
    Left,
    Bottom,
    Right,
}

impl From<settings::DockPosition> for DockPosition {
    fn from(value: settings::DockPosition) -> Self {
        match value {
            settings::DockPosition::Left => Self::Left,
            settings::DockPosition::Bottom => Self::Bottom,
            settings::DockPosition::Right => Self::Right,
        }
    }
}

impl Into<settings::DockPosition> for DockPosition {
    fn into(self) -> settings::DockPosition {
        match self {
            Self::Left => settings::DockPosition::Left,
            Self::Bottom => settings::DockPosition::Bottom,
            Self::Right => settings::DockPosition::Right,
        }
    }
}

impl From<TerminalDockPosition> for DockPosition {
    fn from(value: TerminalDockPosition) -> Self {
        match value {
            TerminalDockPosition::Left => DockPosition::Left,
            TerminalDockPosition::Bottom => DockPosition::Bottom,
            TerminalDockPosition::Right => DockPosition::Right,
        }
    }
}

impl DockPosition {
    fn label(&self) -> &'static str {
        match self {
            Self::Left => ui::t("Left"),
            Self::Bottom => ui::t("Bottom"),
            Self::Right => ui::t("Right"),
        }
    }

    pub fn axis(&self) -> Axis {
        match self {
            Self::Left | Self::Right => Axis::Horizontal,
            Self::Bottom => Axis::Vertical,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct PanelSizeState {
    pub size: Option<Pixels>,
    #[serde(default)]
    pub flex: Option<f32>,
}

struct PanelEntry {
    panel: Arc<dyn PanelHandle>,
    size_state: PanelSizeState,
    active: bool,
    presented: bool,
    _subscriptions: [Subscription; 5],
}

pub struct PanelButtons {
    docks: Vec<Entity<Dock>>,
    position: Option<ToolWindowPosition>,
    _settings_subscription: Subscription,
}

pub(crate) const PANEL_SIZE_STATE_KEY: &str = "dock_panel_size";

fn panel_uses_flexible_width(
    position: DockPosition,
    panel: &dyn PanelHandle,
    window: &Window,
    cx: &App,
) -> bool {
    position.axis() == Axis::Horizontal && panel.has_flexible_size(window, cx)
}

fn resize_panel_entry(
    position: DockPosition,
    entry: &mut PanelEntry,
    size: Option<Pixels>,
    flex: Option<f32>,
    window: &mut Window,
    cx: &mut App,
) -> (&'static str, PanelSizeState) {
    let size = size.map(|size| size.max(RESIZE_HANDLE_SIZE).round());
    let uses_flexible_width = panel_uses_flexible_width(position, entry.panel.as_ref(), window, cx);
    if uses_flexible_width {
        entry.size_state.flex = flex;
    } else {
        entry.size_state.size = size;
    }
    entry.panel.size_state_changed(window, cx);
    (entry.panel.panel_key(), entry.size_state)
}

impl Dock {
    pub fn new(
        position: DockPosition,
        modal_layer: Entity<ModalLayer>,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) -> Entity<Self> {
        let focus_handle = cx.focus_handle();
        let workspace = cx.entity();
        let dock = cx.new(|cx| {
            let focus_subscription =
                cx.on_focus(&focus_handle, window, |dock: &mut Dock, window, cx| {
                    if let Some(active_entry) = dock.active_panel_entry() {
                        active_entry
                            .panel
                            .activation_focus_handle(cx)
                            .focus(window, cx)
                    }
                });
            let zoom_subscription = cx.subscribe(&workspace, |dock, workspace, e: &Event, cx| {
                if matches!(e, Event::ZoomChanged) {
                    let is_zoomed = workspace.read(cx).zoomed.is_some();
                    dock.zoom_layer_open = is_zoomed;
                }
            });
            Self {
                position,
                workspace: workspace.downgrade(),
                panel_entries: Default::default(),
                single_panel_index: None,
                split: None,
                split_extent: px(0.),
                split_minimum: px(0.),
                divider_focus: cx.focus_handle().tab_stop(true),
                pending_split_zoom: None,
                is_open: false,
                hidden_for_width: false,
                focus_handle: focus_handle.clone(),
                _subscriptions: [focus_subscription, zoom_subscription],
                restoration: DockRestoreState::Restoring { pending: None },
                zoom_layer_open: false,
                modal_layer,
            }
        });

        cx.on_focus_in(&focus_handle, window, {
            let dock = dock.downgrade();
            move |workspace, window, cx| {
                let Some(dock) = dock.upgrade() else {
                    return;
                };
                let Some(panel) = dock.read(cx).active_panel() else {
                    return;
                };
                if panel.is_zoomed(window, cx) {
                    workspace.zoomed = Some(panel.to_any().downgrade());
                    workspace.zoomed_position = Some(position);
                } else {
                    workspace.zoomed = None;
                    workspace.zoomed_position = None;
                }
                cx.emit(Event::ZoomChanged);
                workspace.dismiss_zoomed_items_to_reveal(Some(position), window, cx);
                workspace.update_active_view_for_followers(window, cx)
            }
        })
        .detach();

        cx.observe_in(&dock, window, move |workspace, dock, window, cx| {
            // In Agent mode the same panel entity belongs to a tool tab. A dock
            // notification must not also mount it as the window's zoomed content.
            if workspace.is_agent_mode() {
                return;
            }
            if position != DockPosition::Bottom {
                workspace.fit_side_docks(Some(position), window, cx);
            }
            if dock.read(cx).is_visible()
                && let Some(panel) = dock.read(cx).active_panel()
                && panel.is_zoomed(window, cx)
            {
                workspace.zoomed = Some(panel.to_any().downgrade());
                workspace.zoomed_position = Some(position);
                cx.emit(Event::ZoomChanged);
                return;
            }
            if workspace.zoomed_position == Some(position) {
                workspace.zoomed = None;
                workspace.zoomed_position = None;
                cx.emit(Event::ZoomChanged);
            }
        })
        .detach();

        dock
    }

    pub fn position(&self) -> DockPosition {
        self.position
    }

    pub fn is_open(&self) -> bool {
        self.is_open
    }

    pub(super) fn is_visible(&self) -> bool {
        self.is_open && !self.hidden_for_width
    }

    pub(super) fn set_hidden_for_width(&mut self, hidden: bool, cx: &mut Context<Self>) {
        if self.hidden_for_width != hidden {
            self.hidden_for_width = hidden;
            cx.notify();
        }
    }

    fn resizable(&self, cx: &App) -> bool {
        !(self.zoom_layer_open || self.modal_layer.read(cx).has_active_modal())
    }

    pub fn panel<T: Panel>(&self) -> Option<Entity<T>> {
        self.panel_entries
            .iter()
            .find_map(|entry| entry.panel.to_any().downcast().ok())
    }

    pub fn panel_index_for_type<T: Panel>(&self) -> Option<usize> {
        self.panel_entries
            .iter()
            .position(|entry| entry.panel.to_any().downcast::<T>().is_ok())
    }

    pub fn panel_index_for_persistent_name(&self, ui_name: &str, _cx: &App) -> Option<usize> {
        self.panel_entries
            .iter()
            .position(|entry| entry.panel.persistent_name() == ui_name)
    }

    pub fn has_enabled_panel(&self, cx: &App) -> bool {
        self.panel_entries
            .iter()
            .any(|entry| entry.panel.enabled(cx))
    }

    pub(super) fn enabled_panel_index(&self, name: &str, cx: &App) -> Option<usize> {
        self.panel_entries
            .iter()
            .position(|entry| entry.panel.persistent_name() == name && entry.panel.enabled(cx))
    }

    pub(super) fn apply_layout_target(
        &mut self,
        target: Option<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.restoration.discard_pending();
        self.pending_split_zoom = None;
        if let Some(index) = target {
            if let Some(split) = &mut self.split {
                split.primary_open = false;
                split.secondary_open = false;
            }
            self.select_panel(index);
        }
        self.set_open_internal(target.is_some(), window, cx);
        cx.notify();
    }

    pub fn panel_index_for_proto_id(&self, panel_id: PanelId) -> Option<usize> {
        self.panel_entries
            .iter()
            .position(|entry| entry.panel.remote_id() == Some(panel_id))
    }

    pub fn panel_for_id(&self, panel_id: EntityId) -> Option<&Arc<dyn PanelHandle>> {
        self.panel_entries
            .iter()
            .find(|entry| entry.panel.panel_id() == panel_id)
            .map(|entry| &entry.panel)
    }

    pub fn first_enabled_panel_idx(&mut self, cx: &mut Context<Self>) -> anyhow::Result<usize> {
        self.panel_entries
            .iter()
            .position(|entry| entry.panel.enabled(cx))
            .with_context(|| {
                format!(
                    "Couldn't find any enabled panel for the {} dock.",
                    self.position.label()
                )
            })
    }

    fn active_panel_entry(&self) -> Option<&PanelEntry> {
        self.active_panel_index()
            .and_then(|index| self.panel_entries.get(index))
    }

    fn active_panel_entry_mut(&mut self) -> Option<&mut PanelEntry> {
        self.active_panel_index()
            .and_then(|index| self.panel_entries.get_mut(index))
    }

    pub fn set_open(&mut self, open: bool, window: &mut Window, cx: &mut Context<Self>) {
        if open != self.is_open {
            self.restoration.discard_pending();
            self.pending_split_zoom = None;
        }
        self.set_open_internal(open, window, cx);
    }

    fn set_open_internal(&mut self, open: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.set_hidden_for_width(false, cx);
        let changed = self.is_open != open;
        self.is_open = open;
        if open
            && let Some(split) = &mut self.split
            && !split.primary_open
            && !split.secondary_open
        {
            split.primary_open = !split.active_secondary && split.primary.is_some();
            split.secondary_open = split.active_secondary && split.secondary.is_some();
        }
        self.sync_active_panels(window, cx);
        if changed {
            cx.notify();
        }
    }

    pub fn set_panel_zoomed(
        &mut self,
        panel: &AnyView,
        zoomed: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        for entry in &mut self.panel_entries {
            if entry.panel.panel_id() == panel.entity_id() {
                if zoomed != entry.panel.is_zoomed(window, cx) {
                    entry.panel.set_zoomed(zoomed, window, cx);
                }
            } else if entry.panel.is_zoomed(window, cx) {
                entry.panel.set_zoomed(false, window, cx);
            }
        }

        self.workspace
            .update(cx, |workspace, cx| {
                workspace.serialize_workspace(window, cx);
            })
            .ok();
        cx.notify();
    }

    pub fn zoom_out(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        for entry in &mut self.panel_entries {
            if entry.panel.is_zoomed(window, cx) {
                entry.panel.set_zoomed(false, window, cx);
            }
        }
    }

    pub(crate) fn add_panel<T: Panel>(
        &mut self,
        panel: Entity<T>,
        workspace: WeakEntity<Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> usize {
        let priority = panel.read(cx).activation_priority();
        let duplicate = self.panel_entries.iter().position(|entry| {
            entry.panel.activation_priority(cx) == priority
                && (entry.panel.persistent_name() == T::persistent_name()
                    || entry.panel.panel_key() == T::panel_key())
        });
        debug_assert!(
            duplicate.is_none(),
            "Panel `{}` is already registered at priority {priority}",
            T::panel_key()
        );
        if let Some(index) = duplicate {
            return index;
        }

        let id = panel.entity_id();
        let subscriptions = [
            cx.on_focus_in(&panel.focus_handle(cx), window, move |dock, window, cx| {
                dock.focus_group(id, window, cx)
            }),
            cx.observe(&panel, |_, _, cx| cx.notify()),
            cx.observe_global_in::<SettingsStore>(window, {
                let workspace = workspace.clone();
                let panel = panel.clone();

                move |this, window, cx| {
                    let new_position = panel.read(cx).position(window, cx);
                    if new_position == this.position {
                        if this.is_grouped()
                            && !panel.enabled(cx)
                            && let Some(index) = this
                                .panel_entries
                                .iter()
                                .position(|entry| entry.panel.panel_id() == panel.entity_id())
                        {
                            this.close_panel_at(index, window, cx);
                        }
                        return;
                    }

                    let Ok(new_dock) = workspace.update(cx, |workspace, cx| {
                        if panel.is_zoomed(window, cx) {
                            workspace.zoomed_position = Some(new_position);
                        }
                        match new_position {
                            DockPosition::Left => &workspace.left_dock,
                            DockPosition::Bottom => &workspace.bottom_dock,
                            DockPosition::Right => &workspace.right_dock,
                        }
                        .clone()
                    }) else {
                        return;
                    };

                    let panel_id = Entity::entity_id(&panel);
                    let was_visible = this
                        .panel_entries
                        .iter()
                        .any(|entry| entry.panel.panel_id() == panel_id && entry.active);
                    let size_state = this
                        .panel_entries
                        .iter()
                        .find(|entry| entry.panel.panel_id() == panel_id)
                        .map(|entry| entry.size_state)
                        .unwrap_or_default();

                    let previous_axis = this.position.axis();
                    let next_axis = new_position.axis();
                    let size_state = if previous_axis == next_axis {
                        size_state
                    } else {
                        PanelSizeState::default()
                    };

                    if !this.remove_panel(&panel, window, cx) {
                        // Panel was already moved from this dock
                        return;
                    }

                    new_dock.update(cx, |new_dock, cx| {
                        let index =
                            new_dock.add_panel(panel.clone(), workspace.clone(), window, cx);
                        if let Some(added_panel) = new_dock.panel_for_id(panel_id).cloned() {
                            new_dock.set_panel_size_state(added_panel.as_ref(), size_state, cx);
                        }
                        if was_visible {
                            new_dock.activate_panel(index, window, cx);
                            new_dock.set_open(true, window, cx);
                        }
                    });

                    workspace
                        .update(cx, |workspace, cx| {
                            workspace.serialize_workspace(window, cx);
                        })
                        .ok();
                }
            }),
            {
                let panel = panel.clone();
                let mut last_default_size = panel.read(cx).default_size(window, cx);

                cx.observe_global_in::<SettingsStore>(window, move |this, window, cx| {
                    let default_size = panel.read(cx).default_size(window, cx);
                    if default_size == last_default_size {
                        return;
                    }
                    last_default_size = default_size;

                    let panel_id = Entity::entity_id(&panel);
                    if let Some(entry) = this
                        .panel_entries
                        .iter_mut()
                        .find(|entry| entry.panel.panel_id() == panel_id)
                    {
                        entry.size_state.size = None;
                        entry.panel.size_state_changed(window, cx);
                        cx.notify();
                    }
                })
            },
            cx.subscribe_in(&panel, window, move |this, panel, event, window, cx| {
                if let Some(workspace) = workspace.upgrade()
                    && workspace.read(cx).is_agent_mode()
                {
                    // Routing can read this dock, so finish its update first.
                    let event = *event;
                    let focus = panel.clone();
                    window.defer(cx, move |window, cx| {
                        workspace.update(cx, |workspace, cx| {
                            if workspace.is_agent_mode() && workspace.owns_window_chrome() {
                                workspace.route_agent_panel(
                                    T::persistent_name(),
                                    &event,
                                    window,
                                    cx,
                                );
                                if matches!(event, PanelEvent::Activate) {
                                    focus.read(cx).activation_focus_handle(cx).focus(window, cx);
                                }
                            }
                        });
                    });
                    return;
                }
                match event {
                    PanelEvent::ZoomIn => {
                        if let Some(index) = this
                            .panel_entries
                            .iter()
                            .position(|entry| entry.panel.panel_id() == panel.entity_id())
                        {
                            this.activate_panel(index, window, cx);
                        }
                        this.set_panel_zoomed(&panel.to_any(), true, window, cx);
                        if !PanelHandle::panel_focus_handle(panel, cx).contains_focused(window, cx)
                        {
                            window.focus(&panel.read(cx).activation_focus_handle(cx), cx);
                        }
                        workspace
                            .update(cx, |workspace, cx| {
                                workspace.zoomed = Some(panel.downgrade().into());
                                workspace.zoomed_position =
                                    Some(panel.read(cx).position(window, cx));
                                cx.emit(Event::ZoomChanged);
                            })
                            .ok();
                    }
                    PanelEvent::ZoomOut => {
                        this.set_panel_zoomed(&panel.to_any(), false, window, cx);
                        workspace
                            .update(cx, |workspace, cx| {
                                if workspace.zoomed_position == Some(this.position) {
                                    workspace.zoomed = None;
                                    workspace.zoomed_position = None;
                                    cx.emit(Event::ZoomChanged);
                                }
                                cx.notify();
                            })
                            .ok();
                    }
                    PanelEvent::Activate => {
                        if let Some(ix) = this
                            .panel_entries
                            .iter()
                            .position(|entry| entry.panel.panel_id() == Entity::entity_id(panel))
                        {
                            this.activate_panel(ix, window, cx);
                            this.set_open(true, window, cx);
                            window.focus(&panel.read(cx).activation_focus_handle(cx), cx);
                        }
                    }
                    PanelEvent::Close => {
                        if let Some(index) = this.panel_entries.iter().position(|entry| {
                            entry.panel.panel_id() == panel.entity_id() && entry.active
                        }) {
                            let focus = PanelHandle::panel_focus_handle(panel, cx);
                            let panel = panel.downgrade().into();
                            let workspace = workspace.clone();
                            let dock = cx.weak_entity();
                            this.close_panel_at(index, window, cx);
                            // The workspace may need to read this dock. Let the
                            // originating control finish before checking focus.
                            window.defer(cx, move |window, cx| {
                                let Some(workspace) = workspace.upgrade() else {
                                    return;
                                };
                                if dock.upgrade().is_none_or(|dock| dock.read(cx).is_open()) {
                                    return;
                                }
                                workspace.update(cx, |workspace, cx| {
                                    if workspace.is_agent_mode() {
                                        return;
                                    }
                                    let was_zoomed = workspace.zoomed.as_ref() == Some(&panel);
                                    if was_zoomed {
                                        workspace.zoomed = None;
                                        workspace.zoomed_position = None;
                                        cx.emit(Event::ZoomChanged);
                                        cx.notify();
                                    }
                                    if !workspace.owns_window_chrome()
                                        || !focus.contains_focused(window, cx)
                                    {
                                        return;
                                    }
                                    if let Some(pane) = workspace.navigation_pane(window, cx) {
                                        workspace.focus_navigation_pane(&pane, window, cx);
                                    } else if was_zoomed {
                                        // The editor subtree is mounted again on the next draw.
                                        let pane = workspace
                                            .maximized_pane
                                            .as_ref()
                                            .or(workspace.last_active_center_pane.as_ref())
                                            .and_then(WeakEntity::upgrade)
                                            .filter(|pane| workspace.panes.contains(pane))
                                            .unwrap_or_else(|| workspace.active_pane().clone());
                                        workspace.focus_navigation_pane(&pane, window, cx);
                                    }
                                });
                            });
                        }
                    }
                }
            }),
        ];

        // Panels can load concurrently or move between docks. Break ties with the same
        // name used to restore a selection, independent of registration order.
        let index = self.panel_entries.partition_point(|entry| {
            (
                entry.panel.activation_priority(cx),
                entry.panel.persistent_name(),
            ) < (priority, T::persistent_name())
        });
        if let Some(active_index) = self.single_panel_index.as_mut()
            && *active_index >= index
        {
            *active_index += 1;
        }
        let size_state = panel.read(cx).initial_size_state(window, cx);

        self.panel_entries.insert(
            index,
            PanelEntry {
                panel: Arc::new(panel.clone()),
                active: false,
                presented: false,
                size_state,
                _subscriptions: subscriptions,
            },
        );

        self.replay_pending_serialized_state(window, cx);

        if self.split.is_some() {
            self.sync_active_panels(window, cx);
        } else if panel.read(cx).starts_open(window, cx) {
            self.activate_panel_internal(index, window, cx);
            self.set_open_internal(true, window, cx);
        }

        cx.notify();
        index
    }

    pub(crate) fn restore_serialized_state(
        &mut self,
        serialized: DockData,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if serialized.split.is_some() {
            self.restore_groups(serialized, window, cx);
            return;
        }
        self.pending_split_zoom = None;
        self.split = None;
        match &mut self.restoration {
            DockRestoreState::Restoring { pending } => {
                *pending = Some(serialized);
                self.replay_pending_serialized_state(window, cx);
            }
            DockRestoreState::Finished => {
                let active_panel_missing = serialized
                    .active_panel
                    .as_deref()
                    .filter(|_| serialized.visible)
                    .is_some_and(|name| self.panel_index_for_persistent_name(name, cx).is_none());
                if !active_panel_missing {
                    self.apply_serialized_state(&serialized, window, cx);
                }
            }
        }
    }

    fn replay_pending_serialized_state(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(serialized) = self.restoration.pending().cloned() else {
            return;
        };
        let waiting_for_active_panel = serialized
            .active_panel
            .as_deref()
            .filter(|_| serialized.visible)
            .is_some_and(|name| self.panel_index_for_persistent_name(name, cx).is_none());
        if waiting_for_active_panel {
            self.set_open_internal(serialized.visible, window, cx);
        } else {
            self.apply_serialized_state(&serialized, window, cx);
            self.restoration.discard_pending();
        }
    }

    fn apply_serialized_state(
        &mut self,
        serialized: &DockData,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(active_panel) = serialized
            .active_panel
            .as_deref()
            .filter(|_| serialized.visible)
            && let Some(idx) = self.panel_index_for_persistent_name(active_panel, cx)
        {
            self.activate_panel_internal(idx, window, cx);
        }
        if serialized.zoom
            && let Some(panel) = self.active_panel()
        {
            panel.set_zoomed(true, window, cx)
        }
        self.set_open_internal(serialized.visible, window, cx);
    }

    pub(crate) fn finish_restoration(&mut self, cx: &App) {
        self.finish_groups(cx);
        self.restoration = DockRestoreState::Finished;
    }

    pub fn remove_panel<T: Panel>(
        &mut self,
        panel: &Entity<T>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if let Some(panel_ix) = self
            .panel_entries
            .iter()
            .position(|entry| entry.panel.panel_id() == Entity::entity_id(panel))
        {
            self.detach_from_groups(panel_ix, window, cx);
            if let Some(active_panel_index) = self.single_panel_index.as_mut() {
                match panel_ix.cmp(active_panel_index) {
                    std::cmp::Ordering::Less => {
                        *active_panel_index -= 1;
                    }
                    std::cmp::Ordering::Equal => {
                        self.single_panel_index = None;
                        self.set_open(false, window, cx);
                    }
                    std::cmp::Ordering::Greater => {}
                }
            }

            self.panel_entries.remove(panel_ix);
            cx.notify();

            true
        } else {
            false
        }
    }

    pub(super) fn panels(&self) -> impl Iterator<Item = &Arc<dyn PanelHandle>> {
        self.panel_entries.iter().map(|entry| &entry.panel)
    }

    pub fn panels_len(&self) -> usize {
        self.panel_entries.len()
    }

    pub fn activate_panel(&mut self, panel_ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        if Some(panel_ix) != self.selected_index() {
            self.restoration.discard_pending();
            self.pending_split_zoom = None;
        }
        self.activate_panel_internal(panel_ix, window, cx);
    }

    fn activate_panel_internal(
        &mut self,
        panel_ix: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.panel_entries.get(panel_ix).is_none() {
            return;
        }
        if self.selected_index() != Some(panel_ix) || !self.group_open(panel_ix) {
            if self.split.is_some() && self.selected_index() != Some(panel_ix) {
                self.zoom_out(window, cx);
            }
            self.select_panel(panel_ix);
            self.sync_active_panels(window, cx);
            cx.notify();
        }
    }

    pub fn visible_panel(&self) -> Option<&Arc<dyn PanelHandle>> {
        let entry = self.visible_entry()?;
        Some(&entry.panel)
    }

    pub fn active_panel(&self) -> Option<&Arc<dyn PanelHandle>> {
        let panel_entry = self.active_panel_entry()?;
        Some(&panel_entry.panel)
    }

    fn visible_entry(&self) -> Option<&PanelEntry> {
        if self.is_visible() {
            self.active_panel_entry()
        } else {
            None
        }
    }

    pub fn zoomed_panel(&self, window: &Window, cx: &App) -> Option<Arc<dyn PanelHandle>> {
        let entry = self.visible_entry()?;
        if entry.panel.is_zoomed(window, cx) {
            Some(entry.panel.clone())
        } else {
            None
        }
    }

    /// Panel buttons focus this before dispatching their action. A zoomed panel isn't rendered
    /// inside its dock, so the dock's own handle would be outside the frame and the action dropped.
    pub(crate) fn panel_button_focus_handle(&self, window: &Window, cx: &App) -> FocusHandle {
        self.zoomed_panel(window, cx)
            .map(|panel| panel.panel_focus_handle(cx))
            .unwrap_or_else(|| self.focus_handle.clone())
    }

    pub fn active_panel_size(&self) -> Option<PanelSizeState> {
        if self.is_open {
            self.active_panel_entry().map(|entry| entry.size_state)
        } else {
            None
        }
    }

    pub fn stored_panel_size(
        &self,
        panel: &dyn PanelHandle,
        window: &Window,
        cx: &App,
    ) -> Option<Pixels> {
        self.panel_entries
            .iter()
            .find(|entry| entry.panel.panel_id() == panel.panel_id())
            .map(|entry| {
                entry
                    .size_state
                    .size
                    .unwrap_or_else(|| entry.panel.default_size(window, cx))
            })
    }

    pub fn stored_panel_size_state(&self, panel: &dyn PanelHandle) -> Option<PanelSizeState> {
        self.panel_entries
            .iter()
            .find(|entry| entry.panel.panel_id() == panel.panel_id())
            .map(|entry| entry.size_state)
    }

    pub fn stored_active_panel_size(&self, window: &Window, cx: &App) -> Option<Pixels> {
        if !self.is_visible() {
            return None;
        }
        let panel = self.sizing_panel(window, cx)?;
        self.stored_panel_size(panel.as_ref(), window, cx)
    }

    pub fn set_panel_size_state(
        &mut self,
        panel: &dyn PanelHandle,
        size_state: PanelSizeState,
        cx: &mut Context<Self>,
    ) -> bool {
        if let Some(entry) = self
            .panel_entries
            .iter_mut()
            .find(|entry| entry.panel.panel_id() == panel.panel_id())
        {
            entry.size_state = size_state;
            cx.notify();
            true
        } else {
            false
        }
    }

    pub fn toggle_panel_flexible_size(
        &mut self,
        panel: &dyn PanelHandle,
        current_size: Option<Pixels>,
        current_flex: Option<f32>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(entry) = self
            .panel_entries
            .iter_mut()
            .find(|entry| entry.panel.panel_id() == panel.panel_id())
        else {
            return;
        };
        let currently_flexible = entry.panel.has_flexible_size(window, cx);
        if currently_flexible {
            entry.size_state.size = current_size;
        } else {
            entry.size_state.flex = current_flex;
        }
        let panel_key = entry.panel.panel_key();
        let size_state = entry.size_state;
        let workspace = self.workspace.clone();
        entry
            .panel
            .set_flexible_size(!currently_flexible, window, cx);
        entry.panel.size_state_changed(window, cx);
        cx.defer(move |cx| {
            if let Some(workspace) = workspace.upgrade() {
                workspace.update(cx, |workspace, cx| {
                    workspace.persist_panel_size_state(panel_key, size_state, cx);
                });
            }
        });
        cx.notify();
    }

    fn resize_active_panel(
        &mut self,
        size: Option<Pixels>,
        flex: Option<f32>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let position = self.position;
        if let Some(entry) = self.active_panel_entry_mut() {
            let (panel_key, size_state) =
                resize_panel_entry(position, entry, size, flex, window, cx);

            let workspace = self.workspace.clone();
            cx.defer(move |cx| {
                if let Some(workspace) = workspace.upgrade() {
                    workspace.update(cx, |workspace, cx| {
                        workspace.persist_panel_size_state(panel_key, size_state, cx);
                    });
                }
            });
            cx.notify();
        }
    }

    /// Resizes the active panel and, when this dock is included in
    /// `resize_all_panels_in_dock`, all panels using the same sizing mode.
    pub fn resize_panel_sizes(
        &mut self,
        size: Option<Pixels>,
        flex: Option<f32>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.should_resize_all_panels(cx) || self.open_pair().is_some() {
            self.resize_all_panels(size, flex, window, cx);
        } else {
            self.resize_active_panel(size, flex, window, cx);
        }
    }

    /// Resets the active panel and, when this dock is included in
    /// `resize_all_panels_in_dock`, all panels using the same sizing mode.
    pub fn reset_panel_sizes(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.should_resize_all_panels(cx) || self.open_pair().is_some() {
            self.reset_all_panel_sizes(window, cx);
        } else {
            self.reset_active_panel_size(window, cx);
        }
    }

    fn reset_active_panel_size(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let state = PanelSizeState::default();
        self.resize_active_panel(state.size, state.flex, window, cx);
    }

    fn reset_all_panel_sizes(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(active_entry) = self.active_panel_entry() else {
            return;
        };
        let size =
            (!panel_uses_flexible_width(self.position, active_entry.panel.as_ref(), window, cx))
                .then(|| active_entry.panel.default_size(window, cx));
        self.resize_all_panels(size, None, window, cx);
    }

    fn should_resize_all_panels(&self, cx: &App) -> bool {
        WorkspaceSettings::get_global(cx)
            .resize_all_panels_in_dock
            .contains(&self.position)
    }

    fn resize_all_panels(
        &mut self,
        size: Option<Pixels>,
        flex: Option<f32>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(active_panel_index) = self.active_panel_index() else {
            return;
        };

        let active_panel_uses_flexible_width = {
            let Some(active_entry) = self.panel_entries.get(active_panel_index) else {
                return;
            };
            panel_uses_flexible_width(self.position, active_entry.panel.as_ref(), window, cx)
        };
        let mut size_states_to_persist = Vec::new();
        let all = self.should_resize_all_panels(cx);
        for entry in &mut self.panel_entries {
            if entry.active
                || (all
                    && panel_uses_flexible_width(self.position, entry.panel.as_ref(), window, cx)
                        == active_panel_uses_flexible_width)
            {
                size_states_to_persist.push(resize_panel_entry(
                    self.position,
                    entry,
                    size,
                    flex,
                    window,
                    cx,
                ));
            }
        }

        let workspace = self.workspace.clone();
        cx.defer(move |cx| {
            if let Some(workspace) = workspace.upgrade() {
                workspace.update(cx, |workspace, cx| {
                    for (panel_key, size_state) in size_states_to_persist {
                        workspace.persist_panel_size_state(panel_key, size_state, cx);
                    }
                });
            }
        });

        cx.notify();
    }

    pub fn toggle_action(&self) -> Box<dyn Action> {
        match self.position {
            DockPosition::Left => crate::ToggleLeftDock.boxed_clone(),
            DockPosition::Bottom => crate::ToggleBottomDock.boxed_clone(),
            DockPosition::Right => crate::ToggleRightDock.boxed_clone(),
        }
    }

    fn dispatch_context(cx: &App) -> KeyContext {
        let mut dispatch_context = KeyContext::new_with_defaults(cx.platform_info().os);
        dispatch_context.add("Dock");

        dispatch_context
    }

    pub fn clamp_panel_size(&mut self, max_size: Pixels, window: &Window, cx: &mut Context<Self>) {
        if self.is_grouped() {
            // Grouped tools are capped by their container, without overwriting
            // their saved size when the window temporarily shrinks.
            return;
        }
        let max_size = (max_size - RESIZE_HANDLE_SIZE).abs();
        let mut clamped = false;
        for entry in &mut self.panel_entries {
            let uses_flexible_width =
                panel_uses_flexible_width(self.position, entry.panel.as_ref(), window, cx);
            if uses_flexible_width {
                continue;
            }

            let size = entry
                .size_state
                .size
                .unwrap_or_else(|| entry.panel.default_size(window, cx));
            if size > max_size {
                entry.size_state.size = Some(max_size.max(RESIZE_HANDLE_SIZE));
                clamped = true;
            }
        }
        if clamped {
            cx.notify();
        }
    }

    pub(crate) fn load_persisted_size_state(
        workspace: &Workspace,
        panel_key: &'static str,
        cx: &App,
    ) -> Option<PanelSizeState> {
        let workspace_id = workspace
            .database_id()
            .map(|id| i64::from(id).to_string())
            .or(workspace.session_id())?;
        let kvp = KeyValueStore::global(cx);
        let scope = kvp.scoped(PANEL_SIZE_STATE_KEY);
        scope
            .read(&format!("{workspace_id}:{panel_key}"))
            .log_err()
            .flatten()
            .and_then(|json| serde_json::from_str::<PanelSizeState>(&json).log_err())
    }
}

impl Render for Dock {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let dispatch_context = Self::dispatch_context(cx);
        if let Some(entry) = self.visible_entry() {
            let position = self.position;
            let create_resize_handle = || {
                let accent = cx.theme().colors().icon_accent.opacity(0.72);
                let gap = if WorkspaceSettings::get_global(cx)
                    .tool_windows
                    .sidebars
                    .unwrap_or(true)
                {
                    SIDE_GAP
                } else {
                    DOCK_GAP
                };
                let offset = -(RESIZE_HITBOX + gap) / 2.;
                let marker = div()
                    .rounded_full()
                    .group_hover("dock-resize", move |style| style.bg(accent))
                    .map(|marker| match position.axis() {
                        Axis::Horizontal => marker.w(px(2.)).h_full(),
                        Axis::Vertical => marker.h(px(2.)).w_full(),
                    });
                let handle = div()
                    .id("resize-handle")
                    .group("dock-resize")
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(marker)
                    .on_drag(DraggedDock(position), |dock, _, _, cx| {
                        cx.stop_propagation();
                        cx.new(|_| dock.clone())
                    })
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|_, _: &MouseDownEvent, _, cx| {
                            cx.stop_propagation();
                        }),
                    )
                    .on_mouse_up(
                        MouseButton::Left,
                        cx.listener(|dock, e: &MouseUpEvent, window, cx| {
                            if e.click_count == 2 {
                                dock.reset_panel_sizes(window, cx);
                                dock.workspace
                                    .update(cx, |workspace, cx| {
                                        workspace.serialize_workspace(window, cx);
                                    })
                                    .ok();
                                cx.stop_propagation();
                            }
                        }),
                    )
                    .occlude();
                match self.position() {
                    DockPosition::Left => deferred(
                        handle
                            .absolute()
                            .right(offset)
                            .top(px(0.))
                            .h_full()
                            .w(RESIZE_HITBOX)
                            .cursor_col_resize(),
                    ),
                    DockPosition::Bottom => deferred(
                        handle
                            .absolute()
                            .top(offset)
                            .left(px(0.))
                            .w_full()
                            .h(RESIZE_HITBOX)
                            .cursor_row_resize(),
                    ),
                    DockPosition::Right => deferred(
                        handle
                            .absolute()
                            .top(px(0.))
                            .left(offset)
                            .h_full()
                            .w(RESIZE_HITBOX)
                            .cursor_col_resize(),
                    ),
                }
            };

            div()
                .id("dock-panel")
                .key_context(dispatch_context)
                .track_focus(&self.focus_handle(cx))
                .focus_follows_mouse(WorkspaceSettings::get_global(cx).focus_follows_mouse, cx)
                .flex()
                .bg(cx.theme().colors().panel_background)
                .border_color(cx.theme().colors().border)
                .overflow_hidden()
                .map(|this| match self.position().axis() {
                    // Width and height are always set on the workspace wrapper in
                    // render_dock, so fill whatever space the wrapper provides.
                    Axis::Horizontal => this.w_full().h_full().flex_row(),
                    Axis::Vertical => this.h_full().w_full().flex_col(),
                })
                .child(self.render_contents(entry, cx))
                .when(self.resizable(cx), |this| {
                    this.child(create_resize_handle())
                })
        } else {
            div()
                .id("dock-panel")
                .key_context(dispatch_context)
                .track_focus(&self.focus_handle(cx))
        }
    }
}

pub(super) fn tool_drop_zone(slot: ToolWindowPosition) -> impl IntoElement {
    div()
        .id(("tool-window-drop", slot as usize))
        .w_full()
        .flex_1()
        .min_h(px(10.))
        .rounded_md()
        .map(|zone| tool_drop_target(zone, slot))
}

pub(super) fn tool_drop_target<T: InteractiveElement>(element: T, slot: ToolWindowPosition) -> T {
    element
        .drag_over::<DraggedTool>(|style, _, _, cx| {
            style.bg(cx.theme().colors().drop_target_background)
        })
        .on_drop(move |drag: &DraggedTool, window, cx| {
            cx.stop_propagation();
            move_button(
                drag.workspace.clone(),
                drag.name,
                Some(slot),
                Arc::default(),
                None,
                window,
                cx,
            );
        })
}

#[derive(Clone)]
struct DraggedTool {
    name: &'static str,
    icon: IconName,
    workspace: WeakEntity<Workspace>,
}

impl Render for DraggedTool {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .p_1()
            .rounded_md()
            .bg(cx.theme().colors().elevated_surface_background)
            .child(Icon::new(self.icon).color(Color::Accent))
    }
}

fn button_location(
    name: &str,
    dock: DockPosition,
    buttons: &[ToolWindowButton],
) -> (ToolWindowPosition, usize) {
    use ToolWindowPosition::*;
    if let Some((index, button)) = buttons
        .iter()
        .enumerate()
        .find(|(_, button)| button.panel == name)
    {
        return (button.position, index);
    }
    let position = match dock {
        DockPosition::Left => LeftTop,
        DockPosition::Bottom => LeftBottom,
        DockPosition::Right => RightTop,
    };
    (position, usize::MAX)
}

fn place_button(
    buttons: &mut Vec<ToolWindowButton>,
    name: &str,
    position: ToolWindowPosition,
    visible: &[&str],
    before: Option<&str>,
) {
    if before == Some(name) {
        return;
    }
    // Record the target sequence only. Temporarily unavailable tools (such as
    // Maven in a non-Java project) must not lose their saved positions.
    buttons.retain(|item| item.panel != name);
    for &other in visible {
        if other != name && !buttons.iter().any(|item| item.panel == other) {
            buttons.push(ToolWindowButton {
                panel: other.into(),
                position,
            });
        }
    }
    let index = before
        .and_then(|other| buttons.iter().position(|item| item.panel == other))
        .unwrap_or(buttons.len());
    buttons.insert(
        index,
        ToolWindowButton {
            panel: name.into(),
            position,
        },
    );
}

fn move_button(
    workspace: WeakEntity<Workspace>,
    name: &'static str,
    position: Option<ToolWindowPosition>,
    visible: Arc<[&'static str]>,
    before: Option<&'static str>,
    window: &mut Window,
    cx: &mut App,
) {
    use crate::notifications::NotifyTaskExt as _;
    let Some(handle) = workspace.upgrade() else {
        return;
    };
    let fs = handle.read(cx).app_state().fs.clone();
    let result = settings::update_settings_file_with_completion(fs, cx, move |content, _| {
        let tools = content.workspace.tool_windows.get_or_insert_default();
        let buttons = tools.buttons.get_or_insert_default();
        if let Some(position) = position {
            place_button(buttons, name, position, &visible, before);
        } else {
            buttons.retain(|item| item.panel != name);
        }
        if buttons.is_empty() {
            tools.buttons = None;
        }
    });
    cx.spawn(async move |_| -> anyhow::Result<()> { result.await? })
        .detach_and_notify_err(workspace, window, cx);
}

fn button_menu(
    mut menu: ContextMenu,
    workspace: WeakEntity<Workspace>,
    name: &'static str,
    current: ToolWindowPosition,
) -> ContextMenu {
    use ToolWindowPosition::*;
    menu = menu.submenu(ui::t("Move Button"), move |mut menu, _, _| {
        for (position, label) in [
            (LeftTop, ui::t("Upper Left")),
            (LeftBottom, ui::t("Lower Left")),
            (RightTop, ui::t("Upper Right")),
            (RightBottom, ui::t("Lower Right")),
            (Top, ui::t("Top Row")),
            (Bottom, ui::t("Bottom Row")),
        ] {
            let workspace = workspace.clone();
            menu = menu.toggleable_entry(
                label,
                position == current,
                IconPosition::Start,
                None,
                move |window, cx| {
                    if position != current {
                        move_button(
                            workspace.clone(),
                            name,
                            Some(position),
                            Arc::default(),
                            None,
                            window,
                            cx,
                        );
                    }
                },
            );
        }
        let workspace = workspace.clone();
        menu.separator()
            .entry(ui::t("Use Default Position"), None, move |window, cx| {
                move_button(
                    workspace.clone(),
                    name,
                    None,
                    Arc::default(),
                    None,
                    window,
                    cx,
                );
            })
    });
    menu
}

impl PanelButtons {
    pub fn new(dock: Entity<Dock>, cx: &mut Context<Self>) -> Self {
        Self::build(vec![dock], None, cx)
    }

    pub(super) fn group(
        docks: &[Entity<Dock>; 3],
        position: ToolWindowPosition,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::build(docks.to_vec(), Some(position), cx)
    }

    fn build(
        docks: Vec<Entity<Dock>>,
        position: Option<ToolWindowPosition>,
        cx: &mut Context<Self>,
    ) -> Self {
        for dock in &docks {
            cx.observe(dock, |_, _, cx| cx.notify()).detach();
        }
        let settings_subscription = cx.observe_global::<SettingsStore>(|_, cx| cx.notify());
        Self {
            docks,
            position,
            _settings_subscription: settings_subscription,
        }
    }
}

impl Render for PanelButtons {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        use ToolWindowPosition::*;
        let settings = &WorkspaceSettings::get_global(cx).tool_windows;
        let slot = self.position;
        if settings.sidebars.unwrap_or(true) != slot.is_some() {
            return div().hidden().into_any_element();
        }
        let preferences = settings.buttons.as_deref().unwrap_or_default();
        let mut entries = Vec::new();
        for dock in &self.docks {
            let state = dock.read(cx);
            for (index, entry) in state.panel_entries.iter().enumerate() {
                let name = entry.panel.persistent_name();
                let (position, order) = button_location(name, state.position, preferences);
                if slot.is_some_and(|slot| slot != position) {
                    continue;
                }
                if let Some(icon) = entry.panel.icon(window, cx) {
                    entries.push((order, dock, index, entry, icon));
                }
            }
        }
        let Some(primary) = self.docks.first() else {
            return div().into_any_element();
        };
        let primary_position = primary.read(cx).position;
        if slot.is_some() {
            entries.sort_by_key(|(order, _, _, _, _)| *order);
        } else if primary_position == DockPosition::Right {
            entries.reverse();
        }
        let visible: Arc<[_]> = entries
            .iter()
            .map(|(_, _, _, entry, _)| entry.panel.persistent_name())
            .collect();
        let rail = match slot {
            Some(Top | Bottom) => false,
            Some(_) => true,
            None => primary_position == DockPosition::Left,
        };
        let (menu_anchor, menu_attach) = match slot {
            Some(LeftTop) => (Anchor::TopLeft, Anchor::TopRight),
            Some(LeftBottom) => (Anchor::BottomLeft, Anchor::BottomRight),
            Some(RightTop) => (Anchor::TopRight, Anchor::TopLeft),
            Some(RightBottom) => (Anchor::BottomRight, Anchor::BottomLeft),
            Some(Top) => (Anchor::TopLeft, Anchor::BottomLeft),
            Some(Bottom) => (Anchor::BottomLeft, Anchor::TopLeft),
            None if rail => (Anchor::TopLeft, Anchor::TopRight),
            None => (Anchor::BottomRight, Anchor::TopRight),
        };
        let buttons: Vec<_> = entries
            .into_iter()
            .filter_map(|(_, dock_entity, i, entry, icon)| {
                let dock = dock_entity.read(cx);
                let grouped = dock.split.is_some();
                let panel_id = entry.panel.panel_id();
                let is_active_button = dock.group_visible(i)
                    && dock.workspace.upgrade().is_some_and(|workspace| {
                        workspace
                            .read(cx)
                            .zoomed_item()
                            .and_then(|view| view.upgrade())
                            .is_none_or(|view| view.entity_id() == panel_id)
                    });
                let dock_for_click = dock_entity.downgrade();
                let dock_position = dock.position;
                let workspace = dock.workspace.clone();
                let order = visible.clone();
                let icon_tooltip = entry
                    .panel
                    .icon_tooltip(window, cx)
                    .ok_or_else(|| {
                        anyhow::anyhow!("can't render a panel button without an icon tooltip")
                    })
                    .log_err()?;
                let name = entry.panel.persistent_name();
                let panel = entry.panel.clone();
                let supports_flexible = panel.supports_flexible_size(cx);
                let currently_flexible = panel.has_flexible_size(window, cx);
                let dock_for_menu = dock_entity.clone();
                let workspace_for_menu = workspace.clone();
                let drag = DraggedTool {
                    name,
                    icon,
                    workspace: workspace.clone(),
                };

                let luma_button = slot.is_some() && cx.theme().is_luma();
                let focused = luma_button
                    && is_active_button
                    && entry
                        .panel
                        .panel_focus_handle(cx)
                        .contains_focused(window, cx);
                let (action, tooltip) = if is_active_button && grouped {
                    let action = entry.panel.toggle_action(window, cx);
                    let tooltip: SharedString = if ui::is_chinese() {
                        format!("隐藏{icon_tooltip}")
                    } else {
                        format!("Hide {icon_tooltip}")
                    }
                    .into();
                    (action, tooltip)
                } else if is_active_button {
                    let action = dock.toggle_action();

                    let tooltip: SharedString = if ui::is_chinese() {
                        format!("关闭{}停靠区", dock.position.label())
                    } else {
                        format!("Close {} Dock", dock.position.label())
                    }
                    .into();

                    (action, tooltip)
                } else {
                    let action = entry.panel.toggle_action(window, cx);

                    (action, icon_tooltip.into())
                };

                let focus_handle = dock.panel_button_focus_handle(window, cx);
                let status = entry.panel.button_status(cx);
                let description = status.description();

                Some(
                    right_click_menu(name)
                        .menu(move |window, cx| {
                            const POSITIONS: [DockPosition; 3] = [
                                DockPosition::Left,
                                DockPosition::Right,
                                DockPosition::Bottom,
                            ];

                            let panel_hide = panel.hide_button_setting(cx);
                            ContextMenu::build(window, cx, |mut menu, _, cx| {
                                if let Some(slot) = slot {
                                    menu = button_menu(menu, workspace.clone(), name, slot)
                                        .separator();
                                }
                                menu = Dock::group_menu(menu, &dock_for_menu, panel_id, cx);
                                let mut has_position_entries = false;
                                for position in POSITIONS {
                                    if panel.position_is_valid(position, cx) {
                                        let is_current = position == dock_position;
                                        let panel = panel.clone();
                                        menu = menu.toggleable_entry(
                                            if ui::is_chinese() {
                                                format!("停靠到{}", position.label())
                                            } else {
                                                format!("Dock {}", position.label())
                                            },
                                            is_current,
                                            IconPosition::Start,
                                            None,
                                            move |window, cx| {
                                                if !is_current {
                                                    panel.set_position(position, window, cx);
                                                }
                                            },
                                        );
                                        has_position_entries = true;
                                    }
                                }
                                if supports_flexible {
                                    if has_position_entries {
                                        menu = menu.separator();
                                    }
                                    let panel_for_flex = panel.clone();
                                    let dock_for_flex = dock_for_menu.clone();
                                    let workspace_for_flex = workspace_for_menu.clone();
                                    menu = menu.toggleable_entry(
                                        ui::t("Flex Width"),
                                        currently_flexible,
                                        IconPosition::Start,
                                        None,
                                        move |window, cx| {
                                            if !currently_flexible {
                                                if let Some(ws) = workspace_for_flex.upgrade() {
                                                    ws.update(cx, |workspace, cx| {
                                                        workspace.toggle_dock_panel_flexible_size(
                                                            &dock_for_flex,
                                                            panel_for_flex.as_ref(),
                                                            window,
                                                            cx,
                                                        );
                                                    });
                                                }
                                            }
                                        },
                                    );
                                    let panel_for_fixed = panel.clone();
                                    let dock_for_fixed = dock_for_menu.clone();
                                    let workspace_for_fixed = workspace_for_menu.clone();
                                    menu = menu.toggleable_entry(
                                        ui::t("Fixed Width"),
                                        !currently_flexible,
                                        IconPosition::Start,
                                        None,
                                        move |window, cx| {
                                            if currently_flexible {
                                                if let Some(ws) = workspace_for_fixed.upgrade() {
                                                    ws.update(cx, |workspace, cx| {
                                                        workspace.toggle_dock_panel_flexible_size(
                                                            &dock_for_fixed,
                                                            panel_for_fixed.as_ref(),
                                                            window,
                                                            cx,
                                                        );
                                                    });
                                                }
                                            }
                                        },
                                    );
                                }
                                if let Some(hide) = panel_hide {
                                    menu = crate::status_bar::add_hide_button_entry(
                                        menu.separator(),
                                        hide,
                                    );
                                }
                                menu
                            })
                        })
                        .anchor(menu_anchor)
                        .attach(menu_attach)
                        .trigger(move |is_active, window, cx| {
                            let colors = cx.theme().colors();
                            let (icon_color, selected_icon, selected_fill) = if focused {
                                let fill = colors.icon_accent;
                                let foreground = ui::utils::icon_on_accent(fill);
                                (Color::Custom(colors.icon), Color::Custom(foreground), fill)
                            } else if luma_button {
                                (
                                    Color::Custom(colors.icon),
                                    Color::Custom(colors.icon),
                                    colors.ghost_element_active,
                                )
                            } else {
                                (Color::Muted, Color::Accent, colors.ghost_element_selected)
                            };
                            let icon_size = if slot.is_some() {
                                if theme::theme_settings(cx).ui_density(cx)
                                    == theme::UiDensity::Compact
                                {
                                    IconSize::Medium
                                } else {
                                    IconSize::Custom(rems_from_px(20_f32))
                                }
                            } else if rail {
                                IconSize::Custom(rems_from_px(19_f32))
                            } else {
                                IconSize::Small
                            };
                            let shortcut = ui::KeyBinding::for_action(&*action, cx)
                                .keyboard_shortcut_text(window, cx);
                            let button = IconButton::new((name, is_active_button as u64), icon)
                                .icon_size(icon_size)
                                .icon_color(icon_color)
                                .selected_icon_color(selected_icon)
                                .tab_index(0isize)
                                .aria_label(icon_tooltip)
                                .when_some(description.clone(), |button, text| {
                                    button.aria_description(text)
                                })
                                .when_some(shortcut, |button, shortcut| {
                                    button.aria_keyshortcuts(shortcut)
                                })
                                .toggle_state(is_active_button)
                                .on_click({
                                    let action = action.boxed_clone();
                                    let dock = dock_for_click.clone();
                                    move |_, window, cx| {
                                        let Some(dock) = dock.upgrade() else { return };
                                        let Some(index) =
                                            dock.read(cx).panel_entries.iter().position(|entry| {
                                                entry.panel.panel_id() == panel_id
                                                    && entry.panel.enabled(cx)
                                            })
                                        else {
                                            return;
                                        };
                                        if grouped {
                                            let Some(workspace) = dock.read(cx).workspace.upgrade()
                                            else {
                                                return;
                                            };
                                            let owner = workspace.read(cx);
                                            if !owner.owns_window_chrome()
                                                || owner.is_agent_mode()
                                                || !dock.read(cx).is_grouped()
                                            {
                                                return;
                                            }
                                            let covered = owner
                                                .zoomed_item()
                                                .and_then(|item| item.upgrade())
                                                .is_some_and(|item| item.entity_id() != panel_id);
                                            if covered {
                                                workspace.update(cx, |workspace, cx| {
                                                    workspace.dismiss_zoomed_items_to_reveal(
                                                        None, window, cx,
                                                    );
                                                    dock.update(cx, |dock, cx| {
                                                        dock.activate_panel(index, window, cx);
                                                        dock.set_open(true, window, cx);
                                                        if let Some(panel) = dock.active_panel() {
                                                            panel
                                                                .activation_focus_handle(cx)
                                                                .focus(window, cx);
                                                        }
                                                    });
                                                    workspace.serialize_workspace(window, cx);
                                                    cx.notify();
                                                });
                                                return;
                                            }
                                            if is_active_button {
                                                dock.update(cx, |dock, cx| {
                                                    if dock.group_visible(index) {
                                                        dock.close_panel_at(index, window, cx);
                                                    }
                                                });
                                                return;
                                            }
                                        }
                                        window.focus(&focus_handle, cx);
                                        window.dispatch_action(action.boxed_clone(), cx)
                                    }
                                })
                                .when(!is_active, |this| {
                                    this.tooltip(move |_window, cx| {
                                        if let Some(description) = &description {
                                            Tooltip::with_meta(
                                                tooltip.clone(),
                                                Some(&*action),
                                                description.clone(),
                                                cx,
                                            )
                                        } else {
                                            Tooltip::for_action(tooltip.clone(), &*action, cx)
                                        }
                                    })
                                })
                                .render(window, cx)
                                .when(slot.is_some(), |button| {
                                    button
                                        .width(crate::workbench::stripe_button_size(cx))
                                        .height(crate::workbench::stripe_button_size(cx).into())
                                })
                                .when(rail && slot.is_none(), |button| {
                                    button
                                        .width(crate::workbench::tool_button_size())
                                        .height(crate::workbench::tool_button_size().into())
                                });

                            div()
                                .id(name)
                                .debug_selector(|| format!("tool-button-{name}"))
                                .relative()
                                .flex_none()
                                .when_some(slot, |this, slot| {
                                    let order = order.clone();
                                    this.on_drag(drag.clone(), |drag, _, _, cx| {
                                        cx.new(|_| drag.clone())
                                    })
                                    .drag_over::<DraggedTool>(move |style, _, _, cx| {
                                        let style = style
                                            .border_color(cx.theme().colors().drop_target_border);
                                        if rail {
                                            style.border_t_2()
                                        } else {
                                            style.border_l_2()
                                        }
                                    })
                                    .on_drop(
                                        move |drag: &DraggedTool, window, cx| {
                                            cx.stop_propagation();
                                            move_button(
                                                drag.workspace.clone(),
                                                drag.name,
                                                Some(slot),
                                                order.clone(),
                                                Some(name),
                                                window,
                                                cx,
                                            );
                                        },
                                    )
                                })
                                .when(is_active_button, |this| {
                                    this.rounded(px(5.)).bg(selected_fill)
                                })
                                .child(button)
                                .when(is_active_button && rail && slot.is_none(), |this| {
                                    let marker = div()
                                        .absolute()
                                        .left_0()
                                        .top_1p5()
                                        .bottom_1p5()
                                        .w(px(2.))
                                        .rounded_full()
                                        .bg(cx.theme().colors().icon_accent);
                                    if cx.reduce_motion() {
                                        this.child(marker)
                                    } else {
                                        this.child(marker.with_animation(
                                            ("active-tool", i),
                                            Animation::new(std::time::Duration::from_millis(130)),
                                            |marker, progress| {
                                                let inset = rems_from_px(
                                                    6_f32 + 7. * (1. - progress).powi(2),
                                                );
                                                marker.top(inset).bottom(inset)
                                            },
                                        ))
                                    }
                                })
                                .map(|button| status.decorate(button, cx))
                        }),
                )
            })
            .collect();

        if let Some(slot) = slot {
            let horizontal = !rail;
            let empty = buttons.is_empty();
            let row = if horizontal { h_flex() } else { v_flex() };
            let group = row
                .id("tool-window-group")
                .debug_selector(|| format!("tool-window-{slot:?}"))
                .flex_none()
                .gap(px(4.))
                .when(rail, |group| group.items_center())
                .when(horizontal && !empty, |group| {
                    group.w_full().px_1().py(px(2.)).overflow_x_scroll()
                })
                .children(buttons)
                .drag_over::<DraggedTool>(|style, _, _, cx| {
                    style.bg(cx.theme().colors().drop_target_background)
                })
                .on_drop(move |drag: &DraggedTool, window, cx| {
                    cx.stop_propagation();
                    move_button(
                        drag.workspace.clone(),
                        drag.name,
                        Some(slot),
                        visible.clone(),
                        None,
                        window,
                        cx,
                    );
                });
            return group.into_any_element();
        }

        let dock_position = primary_position;
        let has_buttons = !buttons.is_empty();
        if rail {
            return v_flex()
                .flex_none()
                .gap_1()
                .children(buttons)
                .into_any_element();
        }
        h_flex()
            .debug_selector(|| format!("status-tool-buttons-{dock_position:?}"))
            .gap_1()
            .when(
                has_buttons && dock_position == DockPosition::Right,
                |this| this.child(Divider::vertical().color(DividerColor::Border)),
            )
            .children(buttons)
            .when(
                has_buttons && dock_position == DockPosition::Bottom,
                |this| this.child(Divider::vertical().color(DividerColor::Border)),
            )
            .into_any_element()
    }
}

impl StatusItemView for PanelButtons {
    fn set_active_pane_item(
        &mut self,
        _active_pane_item: Option<&dyn crate::ItemHandle>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) {
        // Nothing to do, panel buttons don't depend on the active center item
    }

    fn hide_setting(&self, _: &App) -> Option<HideStatusItem> {
        // Panel buttons are hidden on a per-panel basis through each panel
        // button's own context menu.
        None
    }
}

#[cfg(any(test, feature = "test-support"))]
pub mod test {
    use super::*;
    use gpui::{App, Context, Window, actions, div};

    #[cfg(test)]
    #[gpui::test]
    async fn dock_same_priority_keeps_registration_order_independent_and_selection_stable(
        cx: &mut gpui::TestAppContext,
    ) {
        crate::tests::init_test(cx);
        for agent_first in [false, true] {
            let project = project::Project::test(fs::FakeFs::new(cx.executor()), [], cx).await;
            let (workspace, cx) =
                cx.add_window_view(|window, cx| Workspace::test_new(project, window, cx));
            workspace.update_in(cx, |workspace, window, cx| {
                let agent = cx.new(|cx| TestAgentPanel(cx.focus_handle()));
                let other = cx.new(|cx| TestPanel::new(DockPosition::Right, 0, cx));
                let dock = workspace.right_dock().clone();
                let active = if agent_first {
                    workspace.add_panel(agent.clone(), window, cx);
                    agent.entity_id()
                } else {
                    workspace.add_panel(other.clone(), window, cx);
                    other.entity_id()
                };
                dock.update(cx, |dock, cx| {
                    dock.activate_panel(0, window, cx);
                    dock.set_open(true, window, cx);
                });
                let before = dock.read(cx).snapshot(false);
                if agent_first {
                    workspace.add_panel(other.clone(), window, cx);
                } else {
                    workspace.add_panel(agent, window, cx);
                }
                let dock = dock.read(cx);
                assert_eq!(
                    dock.panels()
                        .map(|panel| panel.persistent_name())
                        .collect::<Vec<_>>(),
                    [
                        TestAgentPanel::persistent_name(),
                        TestPanel::persistent_name()
                    ]
                );
                assert_eq!(
                    dock.active_panel().expect("selected panel").panel_id(),
                    active
                );
                assert_eq!(dock.snapshot(false), before);
                assert_eq!(dock.panel_index_for_type::<TestPanel>(), Some(1));
                assert_eq!(dock.panel_index_for_type::<TestAgentPanel>(), Some(0));
                if !agent_first {
                    assert_eq!(other.read(cx).activation_history, [true]);
                }
            });
        }
    }

    #[cfg(test)]
    #[gpui::test]
    #[cfg_attr(debug_assertions, should_panic(expected = "`TestPanel`"))]
    async fn dock_same_priority_rejects_duplicate_panel_identity(cx: &mut gpui::TestAppContext) {
        crate::tests::init_test(cx);
        let project = project::Project::test(fs::FakeFs::new(cx.executor()), [], cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project, window, cx));
        workspace.update_in(cx, |workspace, window, cx| {
            for _ in 0..2 {
                let panel = cx.new(|cx| TestPanel::new(DockPosition::Bottom, 7, cx));
                workspace.add_panel(panel, window, cx);
            }
            assert_eq!(workspace.bottom_dock().read(cx).panels_len(), 1);
        });
    }

    #[cfg(test)]
    #[gpui::test]
    async fn dock_same_priority_restores_split_names_after_a_position_change(
        cx: &mut gpui::TestAppContext,
    ) {
        crate::tests::init_test(cx);
        let project = project::Project::test(fs::FakeFs::new(cx.executor()), [], cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project, window, cx));
        let secondary = TestPanel::persistent_name().to_owned();
        let saved = DockData {
            visible: true,
            active_panel: Some(secondary.clone()),
            zoom: false,
            split: Some(DockSplitData {
                primary: Some(TestAgentPanel::persistent_name().to_owned()),
                secondary: Some(secondary.clone()),
                secondary_panels: vec![secondary],
                primary_open: true,
                secondary_open: true,
                active_secondary: true,
                proportion: 0.6,
            }),
        };
        let other = workspace.update_in(cx, |workspace, window, cx| {
            let agent = cx.new(|cx| TestAgentPanel(cx.focus_handle()));
            let other = cx.new(|cx| TestPanel::new(DockPosition::Left, 0, cx));
            workspace.add_panel(agent, window, cx);
            workspace.add_panel(other.clone(), window, cx);
            workspace.restore_dock_state(DockPosition::Right, saved.clone(), window, cx);
            other
        });
        other.update_in(cx, |panel, window, cx| {
            panel.set_position(DockPosition::Right, window, cx);
        });
        cx.run_until_parked();
        workspace.update(cx, |workspace, cx| {
            workspace.finish_dock_restoration(cx);
            let dock = workspace.right_dock().read(cx);
            assert_eq!(dock.snapshot(false), saved);
            assert_eq!(dock.group_indices(), [Some(0), Some(1)]);
            assert_eq!(
                dock.active_panel().expect("restored panel").panel_id(),
                other.entity_id()
            );
            assert!(
                workspace
                    .left_dock()
                    .read(cx)
                    .panel::<TestPanel>()
                    .is_none()
            );
        });
    }

    #[cfg(all(test, debug_assertions))]
    #[gpui::test]
    async fn panel_toolbar_follows_density_without_moving_the_glyph_on_activation(
        cx: &mut gpui::TestAppContext,
    ) {
        crate::tests::init_test(cx);
        let project = project::Project::test(fs::FakeFs::new(cx.executor()), [], cx).await;
        let (multi, cx) =
            cx.add_window_view(|window, cx| crate::MultiWorkspace::test_new(project, window, cx));
        let workspace = multi.read_with(&*cx, |multi, _| multi.workspace().clone());
        workspace.update_in(cx, |workspace, window, cx| {
            let mut panel = TestPanel::new(DockPosition::Left, 0, cx);
            panel.status = Some(PanelStatus::default());
            let panel = cx.new(|_| panel);
            workspace.add_panel(panel, window, cx);
        });
        for (density, button_size) in [
            (settings::UiDensity::Compact, 24_f32),
            (settings::UiDensity::Default, 28_f32),
            (settings::UiDensity::Comfortable, 32_f32),
        ] {
            cx.update_global::<SettingsStore, _>(|store, cx| {
                store
                    .update_user_settings(cx, |settings| settings.theme.ui_density = Some(density));
            });
            cx.run_until_parked();
            let extent =
                cx.update(|window, _| rems_from_px(button_size).to_pixels(window.rem_size()));
            let bounds = cx
                .debug_bounds("tool-button-TestPanel")
                .expect("tool button");
            assert_eq!(bounds.size, gpui::size(extent, extent));
            let rail = cx.debug_bounds("left-tool-windows").expect("left sidebar");
            assert_eq!(bounds.size.width, rail.size.width);
            for open in [true, false] {
                workspace.update_in(cx, |workspace, window, cx| {
                    if open {
                        workspace
                            .focus_panel::<TestPanel>(window, cx)
                            .expect("visible panel");
                    } else {
                        workspace.close_panel::<TestPanel>(window, cx);
                    }
                });
                cx.run_until_parked();
                assert_eq!(cx.debug_bounds("tool-button-TestPanel"), Some(bounds));
            }
        }
    }

    #[cfg(all(test, debug_assertions))]
    #[gpui::test]
    async fn panel_badge_survives_collapse_and_never_moves_its_button(
        cx: &mut gpui::TestAppContext,
    ) {
        crate::tests::init_test(cx);
        let project = project::Project::test(fs::FakeFs::new(cx.executor()), [], cx).await;
        let (multi, cx) =
            cx.add_window_view(|window, cx| crate::MultiWorkspace::test_new(project, window, cx));
        let workspace = multi.read_with(&*cx, |multi, _| multi.workspace().clone());
        cx.simulate_accessibility_activation();
        let panel = workspace.update_in(cx, |workspace, window, cx| {
            workspace.register_action(|workspace, _: &ToggleTestPanel, window, cx| {
                workspace.toggle_panel_focus::<TestPanel>(window, cx);
            });
            let panel = cx.new(|cx| {
                let mut panel = TestPanel::new(DockPosition::Bottom, 0, cx);
                panel.status = Some(PanelStatus::default());
                panel
            });
            workspace.add_panel(panel.clone(), window, cx);
            workspace.close_panel::<TestPanel>(window, cx);
            panel
        });
        cx.run_until_parked();
        let bounds = cx.debug_bounds("tool-button-TestPanel").expect("button");
        for (activity, description) in [
            (PanelActivity::Running, ui::t("Running")),
            (PanelActivity::Unknown, ui::t("Exit status unknown")),
            (PanelActivity::Incomplete, ui::t("Partial results")),
            (PanelActivity::Failed, ui::t("Failed")),
            (PanelActivity::Stopped, ui::t("Stopped")),
            (PanelActivity::Completed, ui::t("Completed")),
            (PanelActivity::Idle, ""),
        ] {
            panel.update(cx, |panel, cx| {
                panel.status = Some(PanelStatus {
                    activity,
                    ..Default::default()
                });
                cx.notify();
            });
            cx.run_until_parked();
            assert_eq!(cx.debug_bounds("tool-button-TestPanel"), Some(bounds));
            workspace.update_in(cx, |workspace, window, cx| {
                assert!(!workspace.bottom_dock().read(cx).is_open());
                let tree = window.debug_a11y_tree_json().expect("accessibility tree");
                let tree: serde_json::Value = serde_json::from_str(&tree).expect("valid tree");
                let nodes = tree["nodes"].as_object().expect("tree nodes");
                let button = nodes
                    .values()
                    .find(|node| node["aria"]["label"] == "TestPanel")
                    .expect("named panel button");
                assert_eq!(
                    button["aria"]["description"].as_str().unwrap_or_default(),
                    description
                );
            });
        }
        panel.update(cx, |panel, cx| {
            panel.status = Some(PanelStatus {
                activity: PanelActivity::Failed,
                count: Some(PanelCount::Terminals(152)),
                unread: true,
            });
            cx.notify();
        });
        cx.run_until_parked();
        assert_eq!(cx.debug_bounds("tool-button-TestPanel"), Some(bounds));
        let detail = format!(
            "{} · {} · {} 152",
            ui::t("Failed"),
            ui::t("Unread terminal bell"),
            ui::t("Open terminals")
        );
        for sidebars in [true, false] {
            cx.update_global::<SettingsStore, _>(|store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings
                        .workspace
                        .tool_windows
                        .get_or_insert_default()
                        .sidebars = Some(sidebars);
                });
            });
            cx.run_until_parked();
            let bounds = cx
                .debug_bounds("tool-button-TestPanel")
                .expect("tool button");
            for open in [true, false] {
                cx.simulate_click(
                    bounds.top_right() + gpui::point(px(-4.), px(4.)),
                    gpui::Modifiers::none(),
                );
                cx.run_until_parked();
                workspace.update_in(cx, |workspace, window, cx| {
                    assert_eq!(
                        workspace.bottom_dock().read(cx).is_visible(),
                        open,
                        "click at the badge, sidebars={sidebars}, bounds={bounds:?}"
                    );
                    let tree = window.debug_a11y_tree_json().expect("accessibility tree");
                    let tree: serde_json::Value = serde_json::from_str(&tree).expect("valid tree");
                    let nodes = tree["nodes"].as_object().expect("tree nodes");
                    assert_eq!(
                        nodes
                            .values()
                            .filter(|node| {
                                node["aria"]["label"] == "TestPanel"
                                    && node["aria"]["description"] == detail
                            })
                            .count(),
                        1
                    );
                });
            }
        }
    }

    #[cfg(test)]
    #[test]
    fn panel_badge_does_not_signal_all_clear_with_issues() {
        let mut status = PanelStatus {
            activity: PanelActivity::Completed,
            ..Default::default()
        };
        assert_eq!(status.visible_activity(), PanelActivity::Completed);
        status.count = Some(PanelCount::Issues(1));
        assert_eq!(status.visible_activity(), PanelActivity::Idle);
        assert_eq!(
            status.description().as_deref(),
            Some(format!("{} · {} 1", ui::t("Completed"), ui::t("Problems")).as_str())
        );
        status.activity = PanelActivity::Failed;
        assert_eq!(status.visible_activity(), PanelActivity::Failed);
    }

    #[cfg(test)]
    #[test]
    fn moving_buttons_preserves_hidden_tools_and_sibling_order() {
        use ToolWindowPosition::*;
        let mut buttons = Vec::new();
        place_button(&mut buttons, "MavenPanel", RightTop, &[], None);
        place_button(
            &mut buttons,
            "GitPanel",
            LeftTop,
            &["Project Panel", "Outline Panel"],
            Some("Outline Panel"),
        );
        assert_eq!(
            button_location("MavenPanel", DockPosition::Bottom, &buttons),
            (RightTop, 0)
        );
        assert_eq!(
            button_location("GitPanel", DockPosition::Left, &buttons),
            (LeftTop, 2)
        );
        place_button(&mut buttons, "GitPanel", Bottom, &[], None);
        assert_eq!(buttons.len(), 4);
        assert_eq!(
            button_location("GitPanel", DockPosition::Left, &buttons),
            (Bottom, 3)
        );
        assert_eq!(
            button_location("Outline Panel", DockPosition::Left, &buttons),
            (LeftTop, 2)
        );
    }

    #[cfg(all(test, debug_assertions))]
    #[gpui::test]
    async fn agent_workspace_status_buttons_follow_layout(cx: &mut gpui::TestAppContext) {
        crate::tests::init_test(cx);
        cx.update_global::<SettingsStore, _>(|store, cx| {
            store.update_user_settings(cx, |settings| {
                settings
                    .workspace
                    .tool_windows
                    .get_or_insert_default()
                    .sidebars = Some(false);
            });
        });
        let fs = fs::FakeFs::new(cx.executor());
        let project = project::Project::test(fs, [], cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project, window, cx));
        workspace.update_in(cx, |workspace, window, cx| {
            let agent = cx.new(|cx| TestAgentPanel(cx.focus_handle()));
            workspace.add_panel(agent, window, cx);
        });
        for active in [false, true, false] {
            workspace.update_in(cx, |ws, window, cx| ws.set_agent_mode(active, window, cx));
            cx.run_until_parked();
            for name in ["status-tool-buttons-Bottom", "status-tool-buttons-Right"] {
                assert_eq!(
                    cx.debug_bounds(name).is_some(),
                    !active,
                    "{name} in agent mode {active}"
                );
            }
        }
    }

    pub struct TestAgentPanel(pub FocusHandle);

    impl EventEmitter<PanelEvent> for TestAgentPanel {}
    impl Focusable for TestAgentPanel {
        fn focus_handle(&self, _: &App) -> FocusHandle {
            self.0.clone()
        }
    }
    impl Render for TestAgentPanel {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div().id("test-agent-panel").track_focus(&self.0)
        }
    }
    impl Panel for TestAgentPanel {
        fn persistent_name() -> &'static str {
            "AgentPanel"
        }
        fn panel_key() -> &'static str {
            "agent_panel"
        }
        fn position(&self, _: &Window, _: &App) -> DockPosition {
            DockPosition::Right
        }
        fn position_is_valid(&self, _: DockPosition) -> bool {
            true
        }
        fn set_position(&mut self, _: DockPosition, _: &mut Window, _: &mut Context<Self>) {}
        fn default_size(&self, _: &Window, _: &App) -> Pixels {
            px(300.)
        }
        fn icon(&self, _: &Window, _: &App) -> Option<IconName> {
            None
        }
        fn icon_tooltip(&self, _: &Window, _: &App) -> Option<&'static str> {
            None
        }
        fn toggle_action(&self) -> Box<dyn Action> {
            ToggleTestPanel.boxed_clone()
        }
        fn activation_priority(&self) -> u32 {
            0
        }
        fn enabled(&self, cx: &App) -> bool {
            agent_settings::AgentSettings::get_global(cx).enabled(cx)
        }
    }

    pub struct TestPanel {
        pub status: Option<PanelStatus>,
        pub position: DockPosition,
        pub zoomed: bool,
        pub active: bool,
        /// Keeps track of the values provided to [`Self::set_active`], to allow
        /// inspecting whether the panel was activated or deactivated.
        pub activation_history: Vec<bool>,
        pub focus_handle: FocusHandle,
        pub activation_focus_handle: Option<FocusHandle>,
        pub default_size: Pixels,
        pub flexible: bool,
        pub activation_priority: u32,
        pub pane: Option<Entity<Pane>>,
    }
    actions!(test_only, [ToggleTestPanel]);

    impl EventEmitter<PanelEvent> for TestPanel {}

    impl TestPanel {
        pub fn new(position: DockPosition, activation_priority: u32, cx: &mut App) -> Self {
            Self {
                status: None,
                position,
                zoomed: false,
                active: false,
                activation_history: Vec::new(),
                focus_handle: cx.focus_handle(),
                activation_focus_handle: None,
                default_size: px(300.),
                flexible: false,
                activation_priority,
                pane: None,
            }
        }

        pub fn new_flexible(
            position: DockPosition,
            activation_priority: u32,
            cx: &mut App,
        ) -> Self {
            Self {
                flexible: true,
                ..Self::new(position, activation_priority, cx)
            }
        }

        pub fn new_with_activation_child(
            position: DockPosition,
            activation_priority: u32,
            cx: &mut App,
        ) -> Self {
            Self {
                activation_focus_handle: Some(cx.focus_handle()),
                ..Self::new(position, activation_priority, cx)
            }
        }
    }

    impl Render for TestPanel {
        fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            div()
                .id("test")
                .track_focus(&self.focus_handle(cx))
                .children(self.activation_focus_handle.iter().map(|focus_handle| {
                    div().id("test-activation-child").track_focus(focus_handle)
                }))
        }
    }

    impl Panel for TestPanel {
        fn activation_focus_handle(&self, cx: &App) -> FocusHandle {
            self.activation_focus_handle
                .clone()
                .unwrap_or_else(|| self.focus_handle(cx))
        }

        fn persistent_name() -> &'static str {
            "TestPanel"
        }

        fn panel_key() -> &'static str {
            "TestPanel"
        }

        fn position(&self, _window: &Window, _: &App) -> super::DockPosition {
            self.position
        }

        fn position_is_valid(&self, _: super::DockPosition) -> bool {
            true
        }

        fn set_position(&mut self, position: DockPosition, _: &mut Window, cx: &mut Context<Self>) {
            self.position = position;
            cx.update_global::<SettingsStore, _>(|_, _| {});
        }

        fn default_size(&self, _window: &Window, _: &App) -> Pixels {
            self.default_size
        }

        fn initial_size_state(&self, _window: &Window, _: &App) -> PanelSizeState {
            PanelSizeState {
                size: None,
                flex: None,
            }
        }

        fn supports_flexible_size(&self) -> bool {
            self.flexible
        }

        fn has_flexible_size(&self, _window: &Window, _: &App) -> bool {
            self.flexible
        }

        fn set_flexible_size(
            &mut self,
            flexible: bool,
            _window: &mut Window,
            _cx: &mut Context<Self>,
        ) {
            self.flexible = flexible;
        }

        fn icon(&self, _window: &Window, _: &App) -> Option<ui::IconName> {
            self.status.map(|_| IconName::ListTodo)
        }

        fn icon_tooltip(&self, _window: &Window, _cx: &App) -> Option<&'static str> {
            self.status.map(|_| "TestPanel")
        }

        fn button_status(&self, _: &App) -> PanelStatus {
            self.status.unwrap_or_default()
        }

        fn toggle_action(&self) -> Box<dyn Action> {
            ToggleTestPanel.boxed_clone()
        }

        fn is_zoomed(&self, _window: &Window, _: &App) -> bool {
            self.zoomed
        }

        fn set_zoomed(&mut self, zoomed: bool, _window: &mut Window, _cx: &mut Context<Self>) {
            self.zoomed = zoomed;
        }

        fn set_active(&mut self, active: bool, _window: &mut Window, _cx: &mut Context<Self>) {
            self.active = active;
            self.activation_history.push(active);
        }

        fn activation_priority(&self) -> u32 {
            self.activation_priority
        }

        fn pane(&self) -> Option<Entity<Pane>> {
            self.pane.clone()
        }
    }

    impl Focusable for TestPanel {
        fn focus_handle(&self, _cx: &App) -> FocusHandle {
            self.focus_handle.clone()
        }
    }
}
