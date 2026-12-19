use crate::{
    DockPosition, Pane, PaneRenderContext, PanelHandle, Workspace,
    dock::{DOCK_GAP, PanelEvent},
    workbench,
};
use agent_settings::{AgentSettings, WindowLayout};
use db::kvp::KeyValueStore;
use gpui::{
    AnyWeakView, App, Context, DragMoveEvent, EntityId, Focusable, MouseButton, Render, WeakEntity,
    WeakFocusHandle, Window, deferred, relative,
};
use std::sync::Arc;
use ui::{ContextMenu, ContextMenuEntry, PopoverMenu, Tooltip, prelude::*};
use util::ResultExt as _;

pub(super) const AGENT_PANEL: &str = "AgentPanel";
const PROJECT_PANEL: &str = "Project Panel";
const MODE_KEY: &str = "agent_workspace_mode";

#[derive(Default)]
pub(super) struct AgentWorkspace {
    classic: Option<EditorState>,
    previous_editor: Option<EditorState>,
    requested: Option<bool>,
    tool: Option<&'static str>,
    tool_width: Option<Pixels>,
    collapsed: bool,
    drawer: bool,
    editor: bool,
    expanded: bool,
    split: Option<f32>,
    navigation_width: Option<Pixels>,
    write_preference: Option<gpui::Task<()>>,
}

struct EditorState {
    active: WeakEntity<Pane>,
    panes: Vec<PaneSelection>,
    focus: Option<WeakFocusHandle>,
    zoomed: Option<AnyWeakView>,
    zoomed_position: Option<DockPosition>,
    maximized: Option<WeakEntity<Pane>>,
    bottom: Option<&'static str>,
}

struct PaneSelection {
    pane: WeakEntity<Pane>,
    active: Option<EntityId>,
    preview: Option<EntityId>,
}

impl EditorState {
    fn capture(workspace: &mut Workspace, window: &mut Window, cx: &mut App) -> Self {
        let focus = window
            .focused(cx)
            .filter(|handle| {
                workspace
                    .panes
                    .iter()
                    .any(|p| p.focus_handle(cx).contains(handle, window))
                    || workspace.all_docks().iter().any(|d| {
                        d.read(cx)
                            .visible_panel()
                            .is_some_and(|p| p.panel_focus_handle(cx).contains(handle, window))
                    })
            })
            .map(|h| h.downgrade());
        Self::set_zoom_flag(workspace, false, window, cx);
        let panes = workspace
            .panes
            .iter()
            .map(|pane| {
                let preview = pane.read(cx).preview_item_id();
                // A preview opened in the other mode would otherwise close this item.
                if let Some(id) = preview {
                    pane.update(cx, |pane, _| pane.unpreview_item_if_preview(id));
                }
                PaneSelection {
                    pane: pane.downgrade(),
                    active: pane.read(cx).active_item().map(|item| item.item_id()),
                    preview,
                }
            })
            .collect();
        let bottom = workspace
            .bottom_dock
            .read(cx)
            .visible_panel()
            .map(|panel| panel.persistent_name());
        Self {
            active: workspace.active_pane.downgrade(),
            panes,
            focus,
            zoomed: workspace.zoomed.take(),
            zoomed_position: workspace.zoomed_position.take(),
            maximized: workspace.maximized_pane.take(),
            bottom,
        }
    }

    // The view and its container both record zoom. Leaving either flag behind
    // can close a classic dock on the first focus change in the agent editor.
    fn set_zoom_flag(workspace: &Workspace, zoomed: bool, window: &mut Window, cx: &mut App) {
        let Some(view) = workspace
            .zoomed
            .as_ref()
            .and_then(|handle| handle.upgrade())
        else {
            return;
        };
        if let Some(position) = workspace.zoomed_position {
            let panel = workspace
                .dock_at_position(position)
                .read(cx)
                .panel_for_id(view.entity_id())
                .cloned();
            if let Some(panel) = panel {
                panel.set_zoomed(zoomed, window, cx);
            }
        } else if let Ok(pane) = view.downcast::<Pane>() {
            pane.update(cx, |pane, cx| pane.set_zoomed(zoomed, cx));
        }
    }

    fn restore(self, workspace: &mut Workspace, window: &mut Window, cx: &mut Context<Workspace>) {
        for selection in self.panes {
            let Some(handle) = selection
                .pane
                .upgrade()
                .filter(|p| workspace.panes.contains(p))
            else {
                continue;
            };
            handle.update(cx, |pane, cx| {
                let preview = selection.preview.filter(|id| {
                    pane.items()
                        .any(|item| item.item_id() == *id && !item.is_dirty(cx))
                });
                pane.set_preview_item_id(preview, cx);
                let index = pane
                    .items()
                    .position(|item| Some(item.item_id()) == selection.active);
                if let Some(index) = index.filter(|i| *i != pane.active_item_index()) {
                    pane.activate_item(index, false, false, window, cx);
                }
            });
        }
        if let Some(active) = self
            .active
            .upgrade()
            .filter(|p| workspace.panes.contains(p))
            && active != workspace.active_pane
        {
            workspace.set_active_pane(&active, window, cx);
        }
        workspace.bottom_dock.update(cx, |dock, cx| {
            if dock.visible_panel().map(|p| p.persistent_name()) != self.bottom {
                let target = self
                    .bottom
                    .and_then(|name| dock.enabled_panel_index(name, cx));
                dock.apply_layout_target(target, window, cx);
            }
        });
        workspace.maximized_pane = self
            .maximized
            .filter(|p| p.upgrade().is_some_and(|p| workspace.panes.contains(&p)));
        workspace.zoomed = self.zoomed.filter(|v| v.upgrade().is_some());
        if workspace.zoomed.is_some() {
            workspace.zoomed_position = self.zoomed_position;
        }
        Self::set_zoom_flag(workspace, true, window, cx);
        if !workspace.is_agent_mode() {
            let focus = self
                .focus
                .and_then(|handle| handle.upgrade())
                .unwrap_or_else(|| workspace.fallback_focus_handle(window, cx));
            focus.focus(window, cx);
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Layout {
    drawer: bool,
    navigation: bool,
    navigation_width: Pixels,
    tool_overlay: bool,
    tool_width: Pixels,
    conversation: bool,
    editor: bool,
}

impl AgentWorkspace {
    fn layout(&self, width: Pixels) -> Layout {
        let conversation = !self.editor || (!self.expanded && width >= px(850.));
        let min_work = if conversation && self.editor {
            px(850.)
        } else {
            px(390.)
        };
        let tool_overlay = self.tool.is_some() && width < min_work + px(236.);
        let reserved = if self.tool.is_some() && !tool_overlay {
            px(236.)
        } else {
            px(0.)
        };
        let drawer = width < px(604.)
            || (self.editor && width < px(1176.))
            || width < min_work + px(208.) + reserved;
        let navigation = if drawer {
            self.drawer
        } else {
            !self.collapsed && !self.expanded
        };
        let default_navigation = (width * 0.2).clamp(px(236.), px(272.));
        let navigation_width = self.navigation_width.unwrap_or(default_navigation).clamp(
            px(208.),
            if drawer {
                px(420.).min((width - px(48.)).max(px(208.)))
            } else {
                (width - min_work - reserved).clamp(px(208.), px(420.))
            },
        );
        let left = if navigation && !drawer {
            navigation_width
        } else {
            px(0.)
        };
        let tool_width = if self.tool.is_none() {
            px(0.)
        } else if tool_overlay {
            self.tool_width
                .unwrap_or(px(280.))
                .clamp(px(236.), px(420.))
                .min((width - px(48.)).max(px(0.)))
        } else {
            self.tool_width.unwrap_or(px(280.)).clamp(
                px(236.),
                (width - left - min_work).clamp(px(236.), px(540.)),
            )
        };
        Layout {
            drawer,
            navigation,
            navigation_width,
            tool_overlay,
            tool_width,
            conversation,
            editor: self.editor,
        }
    }

    fn split_fraction(&self, available: Pixels) -> f32 {
        let available = available.max(px(850.));
        self.split
            .unwrap_or(0.47)
            .clamp(px(356.) / available, 1. - px(408.) / available)
    }
}

impl Workspace {
    fn agent_mode_key(&self) -> Option<String> {
        self.database_id().map(|id| i64::from(id).to_string())
    }

    pub(super) fn restore_agent_mode(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let enabled = self.agent_workspace.requested.unwrap_or_else(|| {
            self.agent_mode_key()
                .and_then(|key| {
                    KeyValueStore::global(cx)
                        .scoped(MODE_KEY)
                        .read(&key)
                        .log_err()
                        .flatten()
                })
                .map(|value| value == "agent")
                .unwrap_or_else(|| matches!(AgentSettings::get_layout(cx), WindowLayout::Agent(_)))
        });
        self.apply_agent_mode(enabled, window, cx);
    }

    pub(super) fn agent_mode_requested(&self) -> bool {
        self.agent_workspace
            .requested
            .unwrap_or_else(|| self.is_agent_mode())
    }

    pub fn is_agent_mode(&self) -> bool {
        self.agent_workspace.classic.is_some()
    }

    pub fn agent_mode_available(&self, cx: &App) -> bool {
        self.agent_panel(cx).is_some()
    }

    pub fn agent_editor_open(&self) -> bool {
        self.is_agent_mode() && self.agent_workspace.editor
    }

    pub fn agent_navigation_visible(&self, window: &Window) -> bool {
        self.is_agent_mode()
            && self
                .agent_workspace
                .layout(window.viewport_size().width)
                .navigation
    }

    pub(super) fn agent_tool_visible(&self) -> bool {
        self.is_agent_mode() && self.agent_workspace.tool.is_some()
    }

    pub fn agent_tool_is_overlay(&self, window: &Window) -> bool {
        self.is_agent_mode()
            && self
                .agent_workspace
                .layout(window.viewport_size().width)
                .tool_overlay
    }

    pub fn agent_conversation_visible(&self) -> bool {
        self.is_agent_mode()
            && self
                .agent_workspace
                .layout(self.bounds.size.width)
                .conversation
    }

    fn named_panel(&self, name: &str, cx: &App) -> Option<Arc<dyn PanelHandle>> {
        self.all_docks().into_iter().find_map(|dock| {
            let dock = dock.read(cx);
            if dock.position() == DockPosition::Bottom && name != AGENT_PANEL {
                return None;
            }
            dock.panels()
                .find(|p| p.persistent_name() == name && p.enabled(cx))
                .cloned()
        })
    }

    pub(super) fn agent_side_panel<T: crate::Panel>(
        &self,
        cx: &App,
    ) -> Option<(Arc<dyn PanelHandle>, gpui::Entity<crate::Dock>)> {
        self.all_docks()
            .into_iter()
            .filter(|dock| {
                T::persistent_name() == AGENT_PANEL
                    || dock.read(cx).position() != DockPosition::Bottom
            })
            .find_map(|dock| {
                let panel = dock.read(cx).panel::<T>()?;
                let panel = dock.read(cx).panel_for_id(panel.entity_id())?.clone();
                Some((panel, dock.clone()))
            })
    }

    pub(super) fn agent_panel(&self, cx: &App) -> Option<Arc<dyn PanelHandle>> {
        self.named_panel(AGENT_PANEL, cx)
    }

    pub fn set_agent_mode(&mut self, enabled: bool, window: &mut Window, cx: &mut Context<Self>) {
        if enabled == self.is_agent_mode() || enabled && !self.agent_mode_available(cx) {
            return;
        }
        self.apply_agent_mode(enabled, window, cx);
        if let Some(key) = self.agent_mode_key() {
            let kvp = KeyValueStore::global(cx);
            let previous = self.agent_workspace.write_preference.take();
            self.agent_workspace.write_preference = Some(cx.background_spawn(async move {
                if let Some(previous) = previous {
                    previous.await;
                }
                let mode = if enabled { "agent" } else { "classic" };
                kvp.scoped(MODE_KEY)
                    .write(key, mode.to_string())
                    .await
                    .log_err();
            }));
        }
    }

    pub(super) fn apply_agent_mode(
        &mut self,
        enabled: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.agent_workspace.requested = Some(enabled);
        // A panel can finish loading after the window has switched to a different project.
        if !self.owns_window_chrome() || enabled == self.is_agent_mode() {
            return;
        }
        if enabled {
            let Some(panel) = self.agent_panel(cx) else {
                return;
            };
            let classic = EditorState::capture(self, window, cx);
            self.agent_workspace.classic = Some(classic);
            if let Some(previous) = self.agent_workspace.previous_editor.take() {
                previous.restore(self, window, cx);
            }
            panel.set_agent_workspace_active(true, window, cx);
            if let Some(tool) = self
                .agent_workspace
                .tool
                .and_then(|name| self.named_panel(name, cx))
            {
                tool.set_active(true, window, cx);
            }
            if self.agent_conversation_visible() {
                panel.activation_focus_handle(cx).focus(window, cx);
            } else {
                self.active_pane.focus_handle(cx).focus(window, cx);
            }
        } else if let Some(classic) = self.agent_workspace.classic.take() {
            let agent = self.all_docks().into_iter().find_map(|d| {
                d.read(cx)
                    .panels()
                    .find(|p| p.persistent_name() == AGENT_PANEL)
                    .cloned()
            });
            if let Some(panel) = agent {
                panel.set_agent_workspace_active(false, window, cx);
            }
            self.agent_workspace.drawer = false;
            self.agent_workspace.previous_editor = Some(EditorState::capture(self, window, cx));
            self.deactivate_agent_tool(window, cx);
            classic.restore(self, window, cx);
            self.fit_side_docks(None, window, cx);
        }
        if let Some(multi) = self.multi_workspace().and_then(|weak| weak.upgrade()) {
            // MultiWorkspace may still be activating this project. Retain it after
            // both updates finish, without opening the classic window sidebar.
            let current = cx.entity_id();
            App::defer(cx, move |cx| {
                multi.update(cx, |multi, cx| {
                    if multi.workspace().entity_id() == current {
                        if multi.workspace().read(cx).is_agent_mode() {
                            multi.retain_active_workspace(cx);
                        }
                        cx.notify();
                    }
                });
            });
        }
        cx.notify();
    }

    pub fn show_agent_editor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.is_agent_mode() {
            return;
        }
        if !self.agent_workspace.editor || self.agent_workspace.drawer {
            self.agent_workspace.editor = true;
            self.agent_workspace.drawer = false;
            cx.notify();
        }
        self.dismiss_overlay_tool(window, cx);
    }

    fn dismiss_overlay_tool(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.agent_tool_is_overlay(window) {
            self.select_agent_tool(None, window, cx);
        }
    }

    pub fn toggle_agent_editor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.is_agent_mode() {
            return;
        }
        if self.agent_workspace.editor {
            self.focus_agent_conversation(window, cx);
        } else {
            self.show_agent_editor(window, cx);
            self.active_pane.focus_handle(cx).focus(window, cx);
        }
    }

    fn focus_agent_conversation(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.select_agent_tool(None, window, cx);
        self.agent_workspace.editor = false;
        self.agent_workspace.expanded = false;
        self.agent_workspace.drawer = false;
        if let Some(panel) = self.agent_panel(cx) {
            panel.activation_focus_handle(cx).focus(window, cx);
        }
        cx.notify();
    }

    pub fn toggle_agent_navigation(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.is_agent_mode() {
            return;
        }
        let layout = self.agent_workspace.layout(window.viewport_size().width);
        if layout.drawer {
            if !layout.navigation {
                self.dismiss_overlay_tool(window, cx);
            }
            self.agent_workspace.drawer = !layout.navigation;
        } else {
            self.agent_workspace.expanded = false;
            self.agent_workspace.collapsed = layout.navigation;
        }
        if layout.navigation {
            self.fallback_focus_handle(window, cx).focus(window, cx);
        }
        cx.notify();
    }

    fn deactivate_agent_tool(&self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(panel) = self
            .agent_workspace
            .tool
            .and_then(|name| self.named_panel(name, cx))
            && !self.all_docks().iter().any(|d| {
                d.read(cx)
                    .visible_panel()
                    .is_some_and(|p| p.panel_id() == panel.panel_id())
            })
        {
            panel.set_active(false, window, cx);
        }
    }

    fn select_agent_tool(
        &mut self,
        name: Option<&'static str>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if name == self.agent_workspace.tool || !self.is_agent_mode() {
            return;
        }
        let panel = name.and_then(|name| self.named_panel(name, cx));
        if name.is_some() && panel.is_none() {
            return;
        }
        self.deactivate_agent_tool(window, cx);
        self.agent_workspace.tool = name;
        if let Some(panel) = panel {
            self.agent_workspace.drawer = false;
            panel.set_active(true, window, cx);
        }
        self.refresh_agent_tool_rows(cx);
        cx.notify();
    }

    pub(super) fn refresh_agent_tool_rows(&self, cx: &mut App) {
        // Empty panes are cached independently of the workspace and its side docks.
        if self.agent_editor_open() {
            for pane in self.panes() {
                if pane.read(cx).items_len() == 0 {
                    cx.notify(pane.entity_id());
                }
            }
        }
    }

    fn close_agent_tool(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.select_agent_tool(None, window, cx);
        self.fallback_focus_handle(window, cx).focus(window, cx);
    }

    fn toggle_agent_tool(
        &mut self,
        name: &'static str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.is_agent_mode() || !self.owns_window_chrome() {
            return;
        }
        if self.agent_workspace.tool == Some(name) {
            self.close_agent_tool(window, cx);
        } else if let Some(panel) = self.named_panel(name, cx) {
            self.select_agent_tool(Some(name), window, cx);
            panel.activation_focus_handle(cx).focus(window, cx);
        }
    }

    pub(super) fn route_agent_panel(
        &mut self,
        name: &'static str,
        event: &PanelEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if name == AGENT_PANEL {
            match event {
                PanelEvent::ZoomIn => self.focus_agent_conversation(window, cx),
                PanelEvent::Activate => {
                    self.dismiss_overlay_tool(window, cx);
                    self.agent_workspace.drawer = false;
                    if !self.agent_conversation_visible() {
                        self.focus_agent_conversation(window, cx);
                    }
                    cx.notify();
                }
                PanelEvent::Close => {
                    if !self.agent_editor_open() {
                        self.toggle_agent_editor(window, cx);
                    }
                }
                PanelEvent::ZoomOut => {}
            }
        } else if matches!(event, PanelEvent::Activate | PanelEvent::ZoomIn) {
            self.select_agent_tool(Some(name), window, cx);
        } else if matches!(event, PanelEvent::Close) && self.agent_workspace.tool == Some(name) {
            self.close_agent_tool(window, cx);
        }
    }

    pub(super) fn agent_viewport_changed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.agent_workspace.layout(self.bounds.size.width).drawer {
            self.agent_workspace.drawer = false;
        }
        if !self.agent_conversation_visible()
            && self
                .agent_panel(cx)
                .is_some_and(|p| p.panel_focus_handle(cx).contains_focused(window, cx))
        {
            self.active_pane.focus_handle(cx).focus(window, cx);
        }
        cx.notify();
    }
}

pub(super) struct AgentTool {
    pub(super) label: &'static str,
    pub(super) icon: IconName,
    pub(super) action: Box<dyn gpui::Action>,
    pub(super) target: AgentToolTarget,
}

pub(super) enum AgentToolTarget {
    Panel(AgentPanelToggle),
    Command(&'static str),
}

pub(super) struct AgentPanelToggle {
    pub(super) name: &'static str,
    pub(super) active: bool,
    workspace: WeakEntity<Workspace>,
}

impl AgentPanelToggle {
    pub(super) fn toggle(&self, window: &mut Window, cx: &mut App) {
        self.workspace
            .update(cx, |workspace, cx| {
                workspace.toggle_agent_tool(self.name, window, cx)
            })
            .log_err();
    }
}

#[derive(Clone, Copy)]
enum Splitter {
    Navigation,
    Conversation,
    Tool,
}

impl Render for Splitter {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        gpui::Empty
    }
}

// Keep the gutters inside each resizable slot so a splitter stays centered on
// the pointer. The frame must paint above cached panels and the editor.
fn agent_surface(
    name: &'static str,
    background: gpui::Hsla,
    content: impl IntoElement,
    cx: &App,
) -> gpui::Div {
    div().size_full().px(DOCK_GAP).child(
        div()
            .debug_selector(move || name.into())
            .size_full()
            .relative()
            .overflow_hidden()
            .bg(background)
            .child(content)
            .child(workbench::frame(cx)),
    )
}

impl Workspace {
    fn agent_splitter(
        &self,
        splitter: Splitter,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let id = match splitter {
            Splitter::Navigation => "agent-nav-splitter",
            Splitter::Conversation => "agent-editor-splitter",
            Splitter::Tool => "agent-tool-splitter",
        };
        deferred(
            div()
                .id(id)
                .absolute()
                .h_full()
                .top_0()
                .map(|handle| match splitter {
                    Splitter::Tool => handle.left(px(-5.)),
                    _ => handle.right(px(-5.)),
                })
                .w(px(10.))
                .group(id)
                .flex()
                .justify_center()
                .cursor_col_resize()
                .child(div().w_px().h_full().group_hover(id, |line| {
                    line.bg(cx.theme().colors().icon_accent.opacity(0.72))
                }))
                .on_drag(splitter, |dragged, _, _, cx| {
                    cx.stop_propagation();
                    cx.new(|_| *dragged)
                })
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_mouse_up(
                    MouseButton::Left,
                    cx.listener(move |this, event: &gpui::MouseUpEvent, _, cx| {
                        if event.click_count == 2 {
                            match splitter {
                                Splitter::Navigation => {
                                    this.agent_workspace.navigation_width = None
                                }
                                Splitter::Conversation => this.agent_workspace.split = None,
                                Splitter::Tool => this.agent_workspace.tool_width = None,
                            }
                            cx.notify();
                        }
                        cx.stop_propagation();
                    }),
                )
                .occlude(),
        )
    }

    pub(super) fn agent_editor_tools(&self, window: &Window, cx: &App) -> Vec<AgentTool> {
        let mut tools = Vec::new();
        for dock in [&self.left_dock, &self.right_dock] {
            for panel in dock.read(cx).panels() {
                let name = panel.persistent_name();
                if name == AGENT_PANEL || !panel.enabled(cx) {
                    continue;
                }
                let (label, icon) = if name == PROJECT_PANEL {
                    (ui::t("Files"), IconName::FileTree)
                } else {
                    (
                        panel.icon_tooltip(window, cx).unwrap_or(name),
                        panel.icon(window, cx).unwrap_or(IconName::Blocks),
                    )
                };
                let tool = AgentTool {
                    label,
                    icon,
                    action: panel.toggle_action(window, cx),
                    target: AgentToolTarget::Panel(AgentPanelToggle {
                        name,
                        active: self.agent_workspace.tool == Some(name),
                        workspace: self.weak_self.clone(),
                    }),
                };
                if name == PROJECT_PANEL {
                    tools.insert(0, tool);
                } else {
                    tools.push(tool);
                }
            }
        }
        tools.extend([
            AgentTool {
                label: ui::t("Project Search"),
                icon: IconName::FolderSearch,
                action: Box::new(crate::DeploySearch::default()),
                target: AgentToolTarget::Command("idle-search"),
            },
            AgentTool {
                label: ui::t("New browser tab"),
                icon: IconName::ToolWeb,
                action: Box::new(crate::pane::OpenBrowser),
                target: AgentToolTarget::Command("idle-browser"),
            },
        ]);
        tools
    }

    fn render_agent_tool_menu(&self) -> gpui::Div {
        let workspace = self.weak_self.clone();
        let label = ui::t("Tool Windows");
        let tools = PopoverMenu::new("agent-tools-menu")
            .trigger_with_tooltip(
                IconButton::new("agent-more-tools", IconName::Blocks)
                    .size(ButtonSize::Medium)
                    .width(rems_from_px(28_f32))
                    .tab_index(0isize)
                    .aria_label(label)
                    .icon_color(if self.agent_workspace.tool.is_some() {
                        Color::Accent
                    } else {
                        Color::Muted
                    }),
                Tooltip::text(label),
            )
            .anchor(gpui::Anchor::TopRight)
            .menu(move |window, cx| {
                let owner = workspace.upgrade()?;
                Some(ContextMenu::build(window, cx, |menu, window, cx| {
                    let workspace = owner.read(cx);
                    let focus = workspace
                        .active_item(cx)
                        .map(|item| item.item_focus_handle(cx))
                        .unwrap_or_else(|| workspace.active_pane.focus_handle(cx));
                    let mut menu = menu.context(focus);
                    let mut after_panels = false;
                    for tool in workspace.agent_editor_tools(window, cx) {
                        let entry = match tool.target {
                            AgentToolTarget::Panel(panel) => {
                                after_panels = true;
                                ContextMenuEntry::new(tool.label)
                                    .toggleable(IconPosition::End, panel.active)
                                    .handler_for_action(tool.action, move |window, cx| {
                                        panel.toggle(window, cx)
                                    })
                            }
                            AgentToolTarget::Command(_) => {
                                if after_panels {
                                    menu = menu.separator();
                                    after_panels = false;
                                }
                                ContextMenuEntry::for_action(tool.label, tool.action)
                            }
                        };
                        menu = menu.item(entry.icon(tool.icon));
                    }
                    menu
                }))
            });
        div()
            .debug_selector(|| "agent-editor-tools".into())
            .flex_none()
            .child(tools)
    }

    fn render_agent_navigation(&self, layout: Layout, cx: &mut Context<Self>) -> gpui::Div {
        let threads = self
            .multi_workspace()
            .and_then(|multi| multi.upgrade())
            .and_then(|multi| multi.read(cx).sidebar().map(|sidebar| sidebar.to_any()));
        let mut nav = v_flex()
            .debug_selector(|| "agent-conversation-navigation".into())
            .relative()
            .h_full()
            .w(layout.navigation_width)
            .flex_none()
            .child(agent_surface(
                "agent-navigation-surface",
                cx.theme().colors().panel_background,
                div().size_full().children(threads),
                cx,
            ));
        if layout.drawer {
            nav = nav
                .absolute()
                .top_0()
                .bottom_0()
                .left_0()
                .occlude()
                .shadow_lg();
        } else {
            nav = nav.child(self.agent_splitter(Splitter::Navigation, cx));
        }
        nav
    }

    fn render_agent_tool(&self, layout: Layout, cx: &mut Context<Self>) -> Option<gpui::Div> {
        let panel = self.named_panel(self.agent_workspace.tool?, cx)?;
        let area = v_flex()
            .debug_selector(|| "agent-tools-right".into())
            .relative()
            .h_full()
            .w(layout.tool_width)
            .flex_none()
            .child(agent_surface(
                "agent-tool-surface",
                cx.theme().colors().panel_background,
                panel.to_any(),
                cx,
            ));
        Some(if layout.tool_overlay {
            area.absolute()
                .right_0()
                .top_0()
                .bottom_0()
                .occlude()
                .shadow_lg()
        } else {
            area.child(self.agent_splitter(Splitter::Tool, cx))
        })
    }

    pub(super) fn render_agent_workspace(
        &self,
        render_cx: &PaneRenderContext,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        if let Some(name) = self.agent_workspace.tool
            && self.named_panel(name, cx).is_none()
        {
            // Settings can disable a tool or move its panel to the bottom dock.
            cx.defer_in(window, move |workspace, window, cx| {
                if workspace.is_agent_mode()
                    && workspace.agent_workspace.tool == Some(name)
                    && workspace.named_panel(name, cx).is_none()
                {
                    workspace.select_agent_tool(None, window, cx);
                }
            });
        }
        let state = &self.agent_workspace;
        let width = window.viewport_size().width;
        let layout = state.layout(width);
        let nav_width = if layout.navigation && !layout.drawer {
            layout.navigation_width
        } else {
            px(0.)
        };
        let tool_width = if layout.tool_overlay {
            px(0.)
        } else {
            layout.tool_width
        };
        let fraction = state.split_fraction(width - nav_width - tool_width);
        let colors = cx.theme().colors();
        let border = colors.border_variant;
        let background = colors.editor_background;
        let header_background = colors.panel_background;
        let mut row = h_flex()
            .relative()
            .flex_1()
            .min_h_0()
            .w_full()
            .overflow_hidden()
            .bg(colors.background)
            .when(
                layout.tool_overlay || (layout.drawer && layout.navigation),
                |row| {
                    row.on_key_down(cx.listener(
                        move |this, event: &gpui::KeyDownEvent, window, cx| {
                            if event.keystroke.key == "escape"
                                && !event.keystroke.modifiers.modified()
                            {
                                if layout.drawer && layout.navigation {
                                    this.toggle_agent_navigation(window, cx);
                                } else {
                                    this.close_agent_tool(window, cx);
                                }
                                cx.stop_propagation();
                            }
                        },
                    ))
                },
            )
            .on_drag_move(
                cx.listener(move |workspace, e: &DragMoveEvent<Splitter>, _, cx| {
                    let width = workspace.bounds.size.width;
                    let position = e.event.position.x - workspace.bounds.left();
                    match e.drag(cx) {
                        Splitter::Navigation => {
                            workspace.agent_workspace.navigation_width = Some(position)
                        }
                        Splitter::Conversation => {
                            workspace.agent_workspace.split = Some(
                                (position - nav_width)
                                    / (width - nav_width - tool_width).max(px(1.)),
                            )
                        }
                        Splitter::Tool => {
                            workspace.agent_workspace.tool_width = Some(width - position)
                        }
                    }
                    cx.notify();
                }),
            );
        if layout.navigation && !layout.drawer {
            row = row.child(self.render_agent_navigation(layout, cx));
        }
        let mut work = h_flex().h_full().flex_1().min_w_0().overflow_hidden();
        if layout.conversation
            && let Some(panel) = self.agent_panel(cx)
        {
            work = work.child(
                div()
                    .relative()
                    .h_full()
                    .min_w_0()
                    .when(layout.editor, |area| {
                        area.w(relative(fraction))
                            .flex_none()
                            .child(self.agent_splitter(Splitter::Conversation, cx))
                    })
                    .when(!layout.editor, |area| area.flex_1())
                    .child(agent_surface(
                        "agent-conversation-surface",
                        background,
                        panel.to_any(),
                        cx,
                    )),
            );
        }
        if layout.editor {
            let expand_label = if state.expanded {
                ui::t("Restore Editor")
            } else {
                ui::t("Maximize Editor")
            };
            let controls = h_flex()
                .flex_none()
                .px_2()
                .h(px(44.))
                .w_full()
                .gap_1()
                .bg(header_background)
                .border_b_1()
                .border_color(border)
                .when(!layout.conversation, |row| {
                    row.child(
                        Button::new("agent-back", ui::t("Back to Conversation"))
                            .start_icon(Icon::new(IconName::ArrowLeft).size(IconSize::Small))
                            .size(ButtonSize::Medium)
                            .tab_index(0isize)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.focus_agent_conversation(window, cx)
                            })),
                    )
                })
                .when(layout.conversation, |row| {
                    row.child(
                        Label::new(ui::t("Editor"))
                            .color(Color::Muted)
                            .size(LabelSize::Small),
                    )
                })
                .child(div().flex_1())
                .child(self.render_agent_tool_menu())
                .when(width >= px(850.), |row| {
                    row.child(
                        IconButton::new(
                            "agent-expand",
                            if state.expanded {
                                IconName::Minimize
                            } else {
                                IconName::Maximize
                            },
                        )
                        .size(ButtonSize::Medium)
                        .width(rems_from_px(28_f32))
                        .tab_index(0isize)
                        .aria_label(expand_label)
                        .tooltip(Tooltip::text(expand_label))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.agent_workspace.expanded = !this.agent_workspace.expanded;
                            this.active_pane.focus_handle(cx).focus(window, cx);
                            cx.notify();
                        })),
                    )
                })
                .child(
                    IconButton::new("agent-hide-editor", IconName::Close)
                        .size(ButtonSize::Medium)
                        .width(rems_from_px(28_f32))
                        .tab_index(0isize)
                        .aria_label(ui::t("Hide Editor"))
                        .tooltip(Tooltip::text(ui::t("Hide Editor")))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.focus_agent_conversation(window, cx)
                        })),
                );
            let editor = v_flex().size_full().child(controls).child(
                div()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .child(self.render_center(render_cx, window, cx)),
            );
            work = work.child(
                v_flex()
                    .debug_selector(|| "agent-editor-region".into())
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .child(agent_surface(
                        "agent-editor-surface",
                        background,
                        editor,
                        cx,
                    )),
            );
        }
        row = row.child(work);
        let left_overlay = layout.navigation && layout.drawer;
        if !layout.tool_overlay {
            row = row.children(self.render_agent_tool(layout, cx));
        }
        if left_overlay || layout.tool_overlay {
            row = row.child(
                div()
                    .absolute()
                    .inset_0()
                    .occlude()
                    .bg(gpui::black().opacity(0.22))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _, window, cx| {
                            if left_overlay {
                                this.toggle_agent_navigation(window, cx);
                            } else {
                                this.close_agent_tool(window, cx);
                            }
                            cx.stop_propagation();
                        }),
                    ),
            );
            if left_overlay {
                row = row.child(self.render_agent_navigation(layout, cx));
            } else {
                row = row.children(self.render_agent_tool(layout, cx));
            }
        }
        v_flex()
            .size_full()
            .py(DOCK_GAP)
            .bg(cx.theme().colors().background)
            .child(row)
            .child(div().w_full().px(DOCK_GAP).children(self.render_dock(
                DockPosition::Bottom,
                &self.bottom_dock,
                window,
                cx,
            )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        SplitDirection,
        dock::test::{TestAgentPanel, TestPanel},
        item::test::TestItem,
    };
    use fs::FakeFs;
    use gpui::{TestAppContext, size};
    use project::Project;

    #[test]
    fn right_tool_never_squeezes_the_editor_or_overrides_left_preference() {
        let state = AgentWorkspace {
            tool: Some(PROJECT_PANEL),
            editor: true,
            navigation_width: Some(px(420.)),
            tool_width: Some(px(520.)),
            ..Default::default()
        };
        for width in [
            520., 735., 848., 850., 1024., 1086., 1176., 1280., 1360., 1520., 2560.,
        ] {
            let layout = state.layout(px(width));
            let left = if layout.navigation && !layout.drawer {
                layout.navigation_width
            } else {
                px(0.)
            };
            let right = if layout.tool_overlay {
                px(0.)
            } else {
                layout.tool_width
            };
            let work = px(width) - left - right;
            assert!(
                work >= if layout.conversation {
                    px(850.)
                } else {
                    px(390.)
                }
            );
            assert_eq!(
                layout.tool_overlay,
                width < 626. || (850. ..1086.).contains(&width)
            );
        }
        let wide = state.layout(px(2000.));
        assert_eq!(wide.navigation_width, px(420.));
        assert_eq!(wide.tool_width, px(520.));
    }

    #[test]
    fn responsive_layout_preserves_explicit_choices() {
        let mut state = AgentWorkspace::default();
        assert!(state.layout(px(800.)).navigation);
        assert_eq!(state.layout(px(800.)).navigation_width, px(236.));
        assert_eq!(state.layout(px(1440.)).navigation_width, px(272.));
        state.navigation_width = Some(px(250.));
        assert_eq!(state.layout(px(1440.)).navigation_width, px(250.));
        assert!(!state.layout(px(590.)).navigation);
        state.editor = true;
        let wide = state.layout(px(1440.));
        assert!(wide.navigation && wide.conversation && wide.editor && !wide.drawer);
        let middle = state.layout(px(1024.));
        assert!(!middle.navigation && middle.drawer && middle.conversation && middle.editor);
        let narrow = state.layout(px(736.));
        assert!(!narrow.navigation && !narrow.conversation && narrow.editor);
        state.drawer = true;
        assert!(state.layout(px(736.)).navigation);
        state.collapsed = true;
        assert!(!state.layout(px(1440.)).navigation);
        state.split = Some(0.9);
        assert!(state.split_fraction(px(850.)) * 850. <= 443.);
        state.split = Some(0.01);
        assert!(state.split_fraction(px(850.)) * 850. >= 355.);
    }

    #[gpui::test]
    async fn switching_restores_previews_dirty_splits_and_both_active_tabs(
        cx: &mut TestAppContext,
    ) {
        crate::tests::init_test(cx);
        let project = Project::test(FakeFs::new(cx.executor()), [], cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project, window, cx));
        let original = cx.new(TestItem::new);
        let dirty = cx.new(|cx| TestItem::new(cx).with_dirty(true));
        let review = cx.new(TestItem::new);
        let (left, right) = workspace.update_in(cx, |workspace, window, cx| {
            let panel = cx.new(|cx| TestAgentPanel(cx.focus_handle()));
            workspace.add_panel(panel, window, cx);
            let left = workspace.active_pane().clone();
            let right = workspace.split_pane(left.clone(), SplitDirection::Right, window, cx);
            workspace.add_item(
                right.clone(),
                Box::new(dirty.clone()),
                None,
                false,
                false,
                window,
                cx,
            );
            left.update(cx, |pane, cx| {
                pane.add_item(Box::new(original.clone()), true, true, None, window, cx);
                pane.set_preview_item_id(Some(original.entity_id()), cx);
            });
            (left, right)
        });
        cx.run_until_parked();
        workspace.update_in(cx, |workspace, window, cx| {
            assert_eq!(left.read(cx).preview_item_id(), Some(original.entity_id()));
            workspace.set_agent_mode(true, window, cx);
            assert!(workspace.is_agent_mode());
            assert_eq!(left.read(cx).preview_item_id(), None);
            assert!(!workspace.agent_editor_open());
            workspace.show_agent_editor(window, cx);
            left.update(cx, |pane, cx| {
                pane.add_item(Box::new(review.clone()), true, true, None, window, cx);
                pane.set_preview_item_id(Some(review.entity_id()), cx);
            });
        });
        cx.run_until_parked();
        for _ in 0..2 {
            workspace.update_in(cx, |workspace, window, cx| {
                workspace.set_agent_mode(false, window, cx)
            });
            cx.run_until_parked();
            workspace.read_with(cx, |workspace, cx| {
                assert!(!workspace.is_agent_mode());
                assert_eq!(workspace.panes.len(), 2);
                assert_eq!(
                    left.read(cx).active_item().map(|i| i.item_id()),
                    Some(original.entity_id())
                );
                assert_eq!(left.read(cx).preview_item_id(), Some(original.entity_id()));
                assert!(
                    right
                        .read(cx)
                        .active_item()
                        .is_some_and(
                            |item| item.item_id() == dirty.entity_id() && item.is_dirty(cx)
                        )
                );
            });
            workspace.update_in(cx, |workspace, window, cx| {
                workspace.set_agent_mode(true, window, cx)
            });
            cx.run_until_parked();
            workspace.read_with(cx, |workspace, cx| {
                assert!(workspace.agent_editor_open());
                assert_eq!(
                    left.read(cx).active_item().map(|i| i.item_id()),
                    Some(review.entity_id())
                );
                assert_eq!(left.read(cx).preview_item_id(), Some(review.entity_id()));
            });
        }
    }

    #[gpui::test]
    async fn project_switch_while_agent_panel_loads_preserves_mode_and_focus(
        cx: &mut TestAppContext,
    ) {
        crate::tests::init_test(cx);
        let fs = FakeFs::new(cx.executor());
        let first = Project::test(fs.clone(), [], cx).await;
        let next = Project::test(fs.clone(), [], cx).await;
        let third = Project::test(fs, [], cx).await;
        let (multi, cx) =
            cx.add_window_view(|window, cx| crate::MultiWorkspace::test_new(first, window, cx));
        let first = multi.read_with(cx, |mw, _| mw.workspace().clone());
        first.update_in(cx, |workspace, window, cx| {
            let panel = cx.new(|cx| TestAgentPanel(cx.focus_handle()));
            workspace.add_panel(panel, window, cx);
            workspace.set_agent_mode(true, window, cx);
        });
        cx.run_until_parked();
        multi.read_with(cx, |mw, _| {
            assert!(mw.active_workspace_is_retained());
            assert!(!mw.sidebar_open());
        });
        let (second, third) = multi.update_in(cx, |multi, window, cx| {
            let second = multi.test_add_workspace(next, window, cx);
            let third = multi.test_add_workspace(third, window, cx);
            (second, third)
        });
        let current = cx.new(|cx| TestAgentPanel(cx.focus_handle()));
        third.update_in(cx, |workspace, window, cx| {
            workspace.add_panel(current.clone(), window, cx)
        });
        cx.run_until_parked();
        second.update_in(cx, |workspace, window, cx| {
            let panel = cx.new(|cx| TestAgentPanel(cx.focus_handle()));
            workspace.add_panel(panel, window, cx);
        });
        cx.run_until_parked();
        third.update_in(cx, |workspace, window, cx| {
            assert!(workspace.is_agent_mode());
            assert!(current.focus_handle(cx).is_focused(window));
        });
        multi.update_in(cx, |multi, window, cx| {
            multi.activate(second.clone(), None, window, cx)
        });
        cx.run_until_parked();
        assert!(second.read_with(cx, |workspace, _| workspace.is_agent_mode()));
    }

    #[cfg(debug_assertions)]
    #[gpui::test]
    async fn agent_workspace_editor_tools_track_available_side_panels(cx: &mut TestAppContext) {
        crate::tests::init_test(cx);
        let project = Project::test(FakeFs::new(cx.executor()), [], cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project, window, cx));
        let tool = cx.new(|cx| TestPanel::new(DockPosition::Bottom, 1, cx));
        workspace.update_in(cx, |workspace, window, cx| {
            let agent = cx.new(|cx| TestAgentPanel(cx.focus_handle()));
            workspace.add_panel(agent, window, cx);
            workspace.add_panel(tool.clone(), window, cx);
            workspace.set_agent_mode(true, window, cx);
            workspace.toggle_agent_editor(window, cx);
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("idle-browser").is_some());
        assert!(cx.debug_bounds("idle-tool-TestPanel").is_none());
        cx.update(|window, cx| tool.set_position(DockPosition::Right, window, cx));
        cx.run_until_parked();
        assert!(cx.debug_bounds("idle-tool-TestPanel").is_some());
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.remove_panel(&tool, window, cx);
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("idle-tool-TestPanel").is_none());
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.set_agent_mode(false, window, cx);
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("empty-welcome").is_some());
        assert!(cx.debug_bounds("idle-browser").is_none());
    }

    #[cfg(debug_assertions)]
    #[gpui::test]
    async fn agent_workspace_editor_tools_work_before_and_after_opening_tabs(
        cx: &mut TestAppContext,
    ) {
        use crate::pane::OpenBrowser;
        use gpui::{Modifiers, VisualTestContext};
        use util::path;

        fn click(selector: &'static str, cx: &mut VisualTestContext) {
            let bounds = cx.debug_bounds(selector).expect(selector);
            cx.simulate_click(bounds.center(), Modifiers::none());
            cx.run_until_parked();
            if selector == "agent-editor-tools" {
                // PopoverMenu defers focus until the menu joins the dispatch tree.
                for _ in 0..2 {
                    cx.update(|window, cx| window.simulate_next_frame(cx));
                    cx.run_until_parked();
                }
            }
        }

        crate::tests::init_test(cx);
        cx.update(|cx| cx.bind_keys([gpui::KeyBinding::new("ctrl-u", OpenBrowser, None)]));
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(path!("/root"), serde_json::json!({})).await;
        let project = Project::test(fs, [path!("/root").as_ref()], cx).await;
        let (multi, cx) = cx.add_window_view(|window, cx| {
            let workspace = cx.new(|cx| {
                let mut workspace = Workspace::test_new(project, window, cx);
                workspace.register_action(|workspace, _: &OpenBrowser, window, cx| {
                    let item = cx.new(TestItem::new);
                    workspace.add_item_to_active_pane(Box::new(item), None, true, window, cx);
                });
                workspace
            });
            crate::MultiWorkspace::new(workspace, window, cx)
        });
        let workspace = multi.read_with(cx, |multi, _| multi.workspace().clone());
        let tool = cx.new(|cx| TestPanel::new_with_activation_child(DockPosition::Left, 1, cx));
        let pane = workspace.update_in(cx, |workspace, window, cx| {
            let agent = cx.new(|cx| TestAgentPanel(cx.focus_handle()));
            workspace.add_panel(agent, window, cx);
            workspace.add_panel(tool.clone(), window, cx);
            workspace.active_pane().clone()
        });
        cx.simulate_resize(size(px(1440.), px(800.)));
        cx.run_until_parked();
        assert!(cx.debug_bounds("idle-agent").is_some());
        assert!(cx.debug_bounds("idle-browser").is_none());
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.set_agent_mode(true, window, cx);
            workspace.toggle_agent_editor(window, cx);
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("agent-tool-controls").is_none());
        assert!(cx.debug_bounds("idle-agent").is_none());
        assert!(cx.debug_bounds("idle-find").is_some());
        assert!(cx.debug_bounds("idle-search").is_some());
        assert!(cx.debug_bounds("idle-new").is_some());
        assert!(cx.debug_bounds("idle-tool-AgentPanel").is_none());
        assert!(cx.debug_bounds("KEY_BINDING-u").is_some());
        click("idle-tool-TestPanel", cx);
        cx.update(|window, cx| {
            assert!(tool.read(cx).active);
            assert!(tool.activation_focus_handle(cx).is_focused(window));
        });
        click("agent-editor-tools", cx);
        assert!(cx.debug_bounds("MENU_ICON-Blocks").is_some());
        assert!(cx.debug_bounds("MENU_ITEM-Project Search").is_some());
        assert!(cx.debug_bounds("MENU_ITEM-AgentPanel").is_none());
        assert!(cx.debug_bounds("MENU_ITEM-Files").is_none());
        click("MENU_ITEM-TestPanel", cx);
        assert!(cx.debug_bounds("agent-tools-right").is_none());
        click("idle-browser", cx);
        assert_eq!(pane.read_with(cx, |pane, _| pane.items_len()), 1);
        assert!(cx.debug_bounds("idle-actions").is_none());

        cx.simulate_resize(size(px(524.), px(640.)));
        cx.run_until_parked();
        click("agent-editor-tools", cx);
        assert!(cx.debug_bounds("MENU_ICON-ToolWeb").is_some());
        assert!(cx.debug_bounds("KEY_BINDING-u").is_some());
        click("MENU_ITEM-New browser tab", cx);
        assert_eq!(pane.read_with(cx, |pane, _| pane.items_len()), 2);
        click("agent-editor-tools", cx);
        cx.dispatch_action(menu::SelectLast);
        cx.dispatch_action(menu::Confirm);
        cx.run_until_parked();
        assert_eq!(pane.read_with(cx, |pane, _| pane.items_len()), 3);
        click("agent-editor-tools", cx);
        click("MENU_ITEM-TestPanel", cx);
        assert!(cx.debug_bounds("agent-tools-right").is_some());
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        assert!(cx.debug_bounds("agent-tools-right").is_none());
        assert!(cx.debug_bounds("agent-editor-tools").is_some());
        cx.update(|window, cx| {
            assert!(pane.focus_handle(cx).contains_focused(window, cx));
        });
    }

    #[gpui::test]
    async fn agent_workspace_tools_are_independent_of_threads_and_docks(cx: &mut TestAppContext) {
        crate::tests::init_test(cx);
        let project = Project::test(FakeFs::new(cx.executor()), [], cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project, window, cx));
        cx.simulate_resize(size(px(1520.), px(900.)));
        workspace.update_in(cx, |workspace, window, cx| {
            let agent = cx.new(|cx| TestAgentPanel(cx.focus_handle()));
            let tool = cx.new(|cx| TestPanel::new(DockPosition::Left, 1, cx));
            workspace.add_panel(agent, window, cx);
            workspace.add_panel(tool, window, cx);
            workspace.set_agent_mode(true, window, cx);
            workspace.toggle_agent_navigation(window, cx);
            workspace.focus_panel::<TestPanel>(window, cx);
        });
        cx.run_until_parked();
        workspace.update_in(cx, |workspace, window, cx| {
            assert!(!workspace.agent_navigation_visible(window));
            assert!(workspace.agent_tool_visible());
            assert!(!workspace.left_dock.read(cx).is_open());
            workspace.show_agent_editor(window, cx);
            workspace.toggle_agent_navigation(window, cx);
        });
        cx.run_until_parked();
        let tool = cx.debug_bounds("agent-tools-right").expect("right tool");
        let editor = cx.debug_bounds("agent-editor-region").expect("editor");
        assert!(tool.left() >= editor.right() - px(1.));
        assert_eq!(tool.right(), px(1520.));
        let surfaces = [
            "agent-navigation-surface",
            "agent-conversation-surface",
            "agent-editor-surface",
            "agent-tool-surface",
        ]
        .map(|selector| cx.debug_bounds(selector).expect(selector));
        let [navigation, conversation, code, files] = surfaces;
        cx.update(|window, _| {
            let scale = window.scale_factor();
            let quads = window.painted_quads();
            for surface in surfaces {
                assert!(
                    quads.iter().any(|quad| {
                        quad.bounds == surface.scale(scale)
                            && quad.corner_radii == gpui::Corners::all(px(9.).scale(scale))
                            && quad.border_widths.top == px(1.).scale(scale)
                    }),
                    "missing workbench frame at {surface:?}"
                );
            }
        });
        let gap = DOCK_GAP;
        assert_eq!(navigation.left(), gap);
        assert_eq!(files.right(), tool.right() - gap);
        for (left, right) in [
            (navigation, conversation),
            (conversation, code),
            (code, files),
        ] {
            assert_eq!(right.left() - left.right(), gap * 2.);
            assert_eq!(left.top(), right.top());
            assert_eq!(left.bottom(), right.bottom());
        }
        let handle = gpui::point(navigation.right() + gap, navigation.center().y);
        let moved = handle + gpui::point(px(36.), px(0.));
        let modifiers = gpui::Modifiers::none();
        cx.simulate_mouse_down(handle, MouseButton::Left, modifiers);
        cx.simulate_mouse_move(
            handle + gpui::point(px(8.), px(0.)),
            MouseButton::Left,
            modifiers,
        );
        cx.simulate_mouse_move(moved, MouseButton::Left, modifiers);
        cx.simulate_mouse_up(moved, MouseButton::Left, modifiers);
        cx.run_until_parked();
        let resized = cx
            .debug_bounds("agent-navigation-surface")
            .expect("resized navigation");
        assert_eq!(resized.right() + gap, moved.x);
        cx.simulate_event(gpui::MouseUpEvent {
            position: moved,
            button: MouseButton::Left,
            click_count: 2,
            ..Default::default()
        });
        cx.run_until_parked();
        assert_eq!(
            cx.debug_bounds("agent-navigation-surface"),
            Some(navigation)
        );
        cx.simulate_resize(size(px(960.), px(800.)));
        cx.run_until_parked();
        let overlay = cx.debug_bounds("agent-tool-surface").expect("tool drawer");
        let editor = cx.debug_bounds("agent-editor-surface").expect("editor");
        assert_eq!(overlay.right(), editor.right());
        assert!(overlay.left() > editor.left());
        assert!(cx.debug_bounds("agent-navigation-surface").is_none());
        workspace.update_in(cx, |workspace, window, cx| {
            assert!(workspace.agent_tool_visible());
            workspace.show_agent_editor(window, cx);
            assert!(!workspace.agent_tool_visible());
            assert!(workspace.agent_editor_open());
            workspace.set_agent_mode(false, window, cx);
            assert!(!workspace.left_dock.read(cx).is_open());
        });
    }

    #[gpui::test]
    async fn panel_events_and_narrow_view_do_not_reconfigure_classic_docks(
        cx: &mut TestAppContext,
    ) {
        crate::tests::init_test(cx);
        let project = Project::test(FakeFs::new(cx.executor()), [], cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project, window, cx));
        let agent = cx.new(|cx| TestAgentPanel(cx.focus_handle()));
        let tool = cx.new(|cx| TestPanel::new(DockPosition::Left, 1, cx));
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.add_panel(agent.clone(), window, cx);
            workspace.add_panel(tool.clone(), window, cx);
            workspace.focus_panel::<TestPanel>(window, cx);
        });
        cx.run_until_parked();
        tool.update(cx, |_, cx| cx.emit(PanelEvent::ZoomIn));
        cx.run_until_parked();
        workspace.update_in(cx, |workspace, window, cx| {
            assert_eq!(workspace.zoomed_position, Some(DockPosition::Left));
            workspace.set_agent_mode(true, window, cx);
            workspace.focus_panel::<TestAgentPanel>(window, cx);
            workspace.show_agent_editor(window, cx);
        });
        cx.simulate_resize(size(px(720.), px(650.)));
        cx.run_until_parked();
        workspace.update_in(cx, |workspace, window, cx| {
            assert!(workspace.agent_editor_open());
            assert!(!workspace.agent_conversation_visible());
            assert!(!workspace.agent_navigation_visible(window));
            workspace.toggle_agent_navigation(window, cx);
            assert!(workspace.agent_navigation_visible(window));
        });
        agent.update(cx, |_, cx| cx.emit(PanelEvent::Activate));
        cx.run_until_parked();
        workspace.update_in(cx, |workspace, window, _cx| {
            assert!(workspace.agent_conversation_visible());
            assert!(!workspace.agent_workspace.drawer);
            assert!(workspace.agent_navigation_visible(window));
        });
        cx.simulate_resize(size(px(560.), px(650.)));
        cx.run_until_parked();
        workspace.update_in(cx, |workspace, window, cx| {
            assert!(!workspace.agent_navigation_visible(window));
            workspace.set_agent_mode(false, window, cx);
        });
        cx.run_until_parked();
        workspace.read_with(cx, |workspace, cx| {
            assert!(workspace.left_dock().read(cx).is_open());
            assert!(!workspace.right_dock().read(cx).is_open());
            assert_eq!(workspace.zoomed_position, Some(DockPosition::Left));
        });
    }
}
