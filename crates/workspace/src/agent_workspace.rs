mod tool_tab;

pub(super) use tool_tab::AgentToolTab;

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
    tools: tool_tab::ToolTabs,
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
    layout: Option<crate::PaneGroup>,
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
        Self {
            active: workspace.active_pane.downgrade(),
            panes,
            focus,
            zoomed: workspace.zoomed.take(),
            zoomed_position: workspace.zoomed_position.take(),
            maximized: workspace.maximized_pane.take(),
            layout: Some(crate::PaneGroup::with_root(tool_tab::copy_layout(
                &workspace.center.root,
            ))),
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
        if let Some(layout) = self.layout
            && layout.panes().len() == workspace.panes.len()
            && workspace
                .panes
                .iter()
                .all(|pane| layout.root.contains_pane(pane))
        {
            workspace.center = layout;
        }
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
        let drawer =
            width < px(604.) || (self.editor && width < px(1176.)) || width < min_work + px(208.);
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
                (width - min_work).clamp(px(208.), px(420.))
            },
        );
        Layout {
            drawer,
            navigation,
            navigation_width,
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

    /// Docks and their tabs share the conversation canvas only in the Agent workspace.
    pub fn agent_surface_background(owner: &WeakEntity<Self>, cx: &App) -> Option<gpui::Hsla> {
        owner
            .upgrade()
            .filter(|workspace| workspace.read(cx).is_agent_mode())
            .map(|_| cx.theme().colors().editor_background)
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
            dock.panels()
                .find(|p| p.persistent_name() == name && p.enabled(cx))
                .cloned()
        })
    }

    pub(super) fn agent_dock_panel<T: crate::Panel>(
        &self,
        cx: &App,
    ) -> Option<(Arc<dyn PanelHandle>, gpui::Entity<crate::Dock>)> {
        self.all_docks().into_iter().find_map(|dock| {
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
            self.set_classic_tools_active(false, window, cx);
            let mut restore_editor_focus = false;
            if let Some(previous) = self.agent_workspace.previous_editor.take() {
                restore_editor_focus = self.agent_editor_open() && previous.focus.is_some();
                self.resume_agent_tools(&previous, window, cx);
                previous.restore(self, window, cx);
                self.sync_agent_tool_activity(window, cx);
            }
            panel.set_agent_workspace_active(true, window, cx);
            if self.agent_conversation_visible() && !restore_editor_focus {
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
            let previous = EditorState::capture(self, window, cx);
            self.suspend_agent_tools(&classic, window, cx);
            self.agent_workspace.previous_editor = Some(previous);
            classic.restore(self, window, cx);
            self.set_classic_tools_active(true, window, cx);
            self.fit_side_docks(None, window, cx);
        }
        for pane in self.panes() {
            App::notify(cx, pane.entity_id());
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
        self.sync_agent_tool_activity(window, cx);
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
        self.agent_workspace.editor = false;
        self.agent_workspace.expanded = false;
        self.agent_workspace.drawer = false;
        self.sync_agent_tool_activity(window, cx);
        if let Some(panel) = self.agent_panel(cx) {
            panel.activation_focus_handle(cx).focus(window, cx);
        }
        cx.notify();
    }

    pub(super) fn hide_agent_tools(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.agent_workspace.collapsed = true;
        self.focus_agent_conversation(window, cx);
    }

    pub fn toggle_agent_navigation(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.is_agent_mode() {
            return;
        }
        let layout = self.agent_workspace.layout(window.viewport_size().width);
        if layout.drawer {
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
        } else {
            match event {
                PanelEvent::Activate => self.open_agent_tool(name, false, window, cx),
                PanelEvent::Close => self.close_agent_tool(name, window, cx),
                PanelEvent::ZoomIn => {
                    let restore =
                        self.agent_workspace.expanded && self.agent_panel_tab_active(name, cx);
                    self.open_agent_tool(name, true, window, cx);
                    self.agent_workspace.expanded = !restore;
                    cx.notify();
                }
                PanelEvent::ZoomOut => {
                    self.agent_workspace.expanded = false;
                    cx.notify();
                }
            }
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
}

impl Render for Splitter {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        gpui::Empty
    }
}

// Keep the gutters inside each resizable slot so a splitter stays centered on
// the pointer. The frame must paint above cached panels and the editor.
fn agent_surface(
    workspace: &Workspace,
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
            .child(workbench::frame(
                false,
                workspace.project_gradient.clone(),
                cx,
            )),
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
        };
        deferred(
            div()
                .id(id)
                .absolute()
                .h_full()
                .top_0()
                .right(px(-5.))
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
        for dock in [&self.left_dock, &self.right_dock, &self.bottom_dock] {
            for panel in dock.read(cx).panels() {
                let name = panel.persistent_name();
                if name == AGENT_PANEL || !panel.enabled(cx) {
                    continue;
                }
                let (label, icon) = tool_tab::panel_presentation(panel.as_ref(), window, cx);
                let tool = AgentTool {
                    label,
                    icon,
                    action: panel.toggle_action(window, cx),
                    target: AgentToolTarget::Panel(AgentPanelToggle {
                        name,
                        active: self.agent_panel_tab_active(name, cx),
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
                action: Box::new(zed_actions::search::FindInFiles),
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
                IconButton::new("agent-more-tools", IconName::Plus)
                    .size(ButtonSize::Medium)
                    .width(rems_from_px(28_f32))
                    .tab_index(0isize)
                    .aria_label(label)
                    .icon_color(if self.agent_tool_visible() {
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
                    let mut menu = menu
                        .context(focus)
                        .action_with_icon(
                            ui::t("New File"),
                            IconName::FileAdd,
                            Box::new(crate::NewFile),
                        )
                        .action_with_icon(
                            ui::t("Open File"),
                            IconName::FolderOpen,
                            Box::new(crate::ToggleFileFinder::default()),
                        )
                        .action_with_icon(
                            ui::t("Search Symbols"),
                            IconName::Code,
                            Box::new(zed_actions::search::FindSymbol),
                        )
                        .action_with_icon(
                            ui::t("New Terminal"),
                            IconName::Terminal,
                            Box::new(crate::NewTerminal::default()),
                        )
                        .action_with_icon(
                            ui::t("New Center Terminal"),
                            IconName::TerminalAlt,
                            Box::new(crate::NewCenterTerminal::default()),
                        )
                        .separator();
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

    pub(super) fn render_agent_controls(
        &self,
        window: &Window,
        split: Option<gpui::AnyElement>,
    ) -> gpui::Div {
        let width = window.viewport_size().width;
        let layout = self.agent_workspace.layout(width);
        let expanded = self.agent_workspace.expanded;
        let label = if expanded {
            ui::t("Restore tool area")
        } else {
            ui::t("Maximize tool area")
        };
        let workspace = self.weak_self.clone();
        let hide = move |_: &gpui::ClickEvent, window: &mut Window, cx: &mut App| {
            workspace
                .update(cx, |workspace, cx| {
                    workspace.focus_agent_conversation(window, cx)
                })
                .log_err();
        };
        let workspace = self.weak_self.clone();
        h_flex()
            .flex_none()
            .gap_0p5()
            .when(!layout.conversation, |row| {
                row.child(
                    IconButton::new("agent-back", IconName::ArrowLeft)
                        .size(ButtonSize::Medium)
                        .width(rems_from_px(28_f32))
                        .aria_label(ui::t("Back to Conversation"))
                        .tooltip(Tooltip::text(ui::t("Back to Conversation")))
                        .tab_index(0isize)
                        .on_click(hide.clone()),
                )
            })
            .child(self.render_agent_tool_menu())
            .children(split)
            .when(width >= px(850.), |row| {
                row.child(
                    div()
                        .debug_selector(|| "agent-tool-area-expand".into())
                        .child(
                            IconButton::new(
                                "agent-expand",
                                if expanded {
                                    IconName::Minimize
                                } else {
                                    IconName::Maximize
                                },
                            )
                            .size(ButtonSize::Medium)
                            .width(rems_from_px(28_f32))
                            .tab_index(0isize)
                            .aria_label(label)
                            .tooltip(Tooltip::text(label))
                            .on_click(move |_, window, cx| {
                                workspace
                                    .update(cx, |workspace, cx| {
                                        workspace.agent_workspace.expanded =
                                            !workspace.agent_workspace.expanded;
                                        workspace.active_pane.focus_handle(cx).focus(window, cx);
                                        cx.notify();
                                    })
                                    .log_err();
                            }),
                        ),
                )
            })
            .when(layout.conversation, |row| {
                row.child(
                    IconButton::new("agent-hide-editor", IconName::Close)
                        .size(ButtonSize::Medium)
                        .width(rems_from_px(28_f32))
                        .tab_index(0isize)
                        .aria_label(ui::t("Hide tool area"))
                        .tooltip(Tooltip::text(ui::t("Hide tool area")))
                        .on_click(hide),
                )
            })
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
                self,
                "agent-navigation-surface",
                cx.theme().colors().editor_background,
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

    pub(super) fn render_agent_workspace(
        &self,
        render_cx: &PaneRenderContext,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let state = &self.agent_workspace;
        let width = window.viewport_size().width;
        let layout = state.layout(width);
        let nav_width = if layout.navigation && !layout.drawer {
            layout.navigation_width
        } else {
            px(0.)
        };
        let fraction = state.split_fraction(width - nav_width);
        let colors = cx.theme().colors();
        let border = colors.border_variant;
        let background = colors.editor_background;
        let frame_background = self.frame_background(cx);
        let mut row = h_flex()
            .relative()
            .flex_1()
            .min_h_0()
            .w_full()
            .overflow_hidden()
            .bg(frame_background)
            .when(layout.drawer && layout.navigation, |row| {
                row.on_key_down(
                    cx.listener(move |this, event: &gpui::KeyDownEvent, window, cx| {
                        if event.keystroke.key == "escape" && !event.keystroke.modifiers.modified()
                        {
                            this.toggle_agent_navigation(window, cx);
                            cx.stop_propagation();
                        }
                    }),
                )
            })
            .on_drag_move(
                cx.listener(move |workspace, e: &DragMoveEvent<Splitter>, _, cx| {
                    let width = workspace.bounds.size.width;
                    let position = e.event.position.x - workspace.bounds.left();
                    match e.drag(cx) {
                        Splitter::Navigation => {
                            workspace.agent_workspace.navigation_width = Some(position)
                        }
                        Splitter::Conversation => {
                            workspace.agent_workspace.split =
                                Some((position - nav_width) / (width - nav_width).max(px(1.)))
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
                        self,
                        "agent-conversation-surface",
                        background,
                        panel.to_any(),
                        cx,
                    )),
            );
        }
        if layout.editor {
            let pane = self.active_pane.read(cx);
            let inline = self.panes.len() == 1 && pane.items_len() > 0 && pane.shows_agent_tabs(cx);
            let editor = v_flex()
                .size_full()
                .when(!inline, |editor| {
                    editor.child(
                        h_flex()
                            .debug_selector(|| "agent-tool-area-header".into())
                            .flex_none()
                            .px_1()
                            .h(px(34.))
                            .w_full()
                            .justify_end()
                            .bg(background)
                            .border_b_1()
                            .border_color(border)
                            .child(self.render_agent_controls(window, None)),
                    )
                })
                .child(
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
                        self,
                        "agent-editor-surface",
                        background,
                        editor,
                        cx,
                    )),
            );
        }
        row = row.child(work);
        if layout.navigation && layout.drawer {
            row = row
                .child(
                    div()
                        .absolute()
                        .inset_0()
                        .occlude()
                        .bg(gpui::black().opacity(0.22))
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _, window, cx| {
                                this.toggle_agent_navigation(window, cx);
                                cx.stop_propagation();
                            }),
                        ),
                )
                .child(self.render_agent_navigation(layout, cx));
        }
        v_flex()
            .size_full()
            .py(DOCK_GAP)
            .bg(frame_background)
            .child(row)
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
    use gpui::{Axis, Modifiers, Point, TestAppContext, VisualTestContext, point, size};
    use project::Project;

    #[test]
    fn agent_workspace_editor_never_squeezes_the_conversation_or_overrides_left_preference() {
        let state = AgentWorkspace {
            editor: true,
            navigation_width: Some(px(420.)),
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
            let work = px(width) - left;
            assert!(
                work >= if layout.conversation {
                    px(850.)
                } else {
                    px(390.)
                }
            );
        }
        assert_eq!(state.layout(px(2000.)).navigation_width, px(420.));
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
    async fn agent_workspace_editor_tools_track_available_panels(cx: &mut TestAppContext) {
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
        assert!(cx.debug_bounds("idle-tool-TestPanel").is_some());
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
        assert!(cx.debug_bounds("agent-tools-right").is_none());
        assert!(cx.debug_bounds("idle-actions").is_none());
        assert_eq!(pane.read_with(cx, |pane, _| pane.items_len()), 1);
        assert!(cx.debug_bounds("agent-tool-tab-TestPanel").is_some());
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
        assert!(cx.debug_bounds("agent-tool-tab-TestPanel").is_some());
        assert_eq!(pane.read_with(cx, |pane, _| pane.items_len()), 4);
        cx.dispatch_action(crate::pane::CloseActiveItem::default());
        cx.run_until_parked();
        assert!(cx.debug_bounds("agent-tool-tab-TestPanel").is_none());
        assert_eq!(pane.read_with(cx, |pane, _| pane.items_len()), 3);
        assert!(cx.debug_bounds("agent-editor-tools").is_some());
        cx.update(|window, cx| {
            assert!(pane.focus_handle(cx).contains_focused(window, cx));
        });
    }

    fn drag(start: Point<Pixels>, end: Point<Pixels>, cx: &mut VisualTestContext) {
        let modifiers = Modifiers::none();
        cx.simulate_mouse_down(start, MouseButton::Left, modifiers);
        for position in [start + point(px(9.), px(0.)), end] {
            cx.simulate_mouse_move(position, MouseButton::Left, modifiers);
            cx.run_until_parked();
        }
        cx.simulate_mouse_up(end, MouseButton::Left, modifiers);
        cx.run_until_parked();
    }

    #[gpui::test]
    async fn agent_workspace_rejects_dragging_a_tool_into_its_nested_pane(cx: &mut TestAppContext) {
        crate::tests::init_test(cx);
        let project = Project::test(FakeFs::new(cx.executor()), [], cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project, window, cx));
        let (pane, nested) = workspace.update_in(cx, |workspace, window, cx| {
            let agent = cx.new(|cx| TestAgentPanel(cx.focus_handle()));
            let nested = cx.new(|cx| {
                Pane::new(
                    workspace.weak_handle(),
                    workspace.project().clone(),
                    Default::default(),
                    None,
                    Box::new(crate::NewFile),
                    false,
                    window,
                    cx,
                )
            });
            let tool = cx.new(|cx| {
                let mut tool = TestPanel::new(DockPosition::Bottom, 1, cx);
                tool.pane = Some(nested.clone());
                tool
            });
            workspace.add_panel(agent, window, cx);
            workspace.add_panel(tool, window, cx);
            workspace.set_agent_mode(true, window, cx);
            workspace.focus_panel::<TestPanel>(window, cx);
            (workspace.active_pane().clone(), nested)
        });
        cx.run_until_parked();
        let item = pane.read_with(cx, |pane, _| pane.active_item().expect("tool"));
        let dragged = crate::DraggedTab {
            pane: pane.clone(),
            item,
            ix: 0,
            detail: 0,
            is_active: true,
        };
        nested.update_in(cx, |pane, window, cx| {
            pane.handle_tab_drop(&dragged, 0, true, window, cx)
        });
        cx.run_until_parked();
        assert_eq!(nested.read_with(cx, |pane, _| pane.items_len()), 0);
        assert_eq!(pane.read_with(cx, |pane, _| pane.items_len()), 1);
    }

    #[gpui::test]
    async fn agent_workspace_single_tool_splits_without_cloning_and_restores_its_dock(
        cx: &mut TestAppContext,
    ) {
        crate::tests::init_test(cx);
        let project = Project::test(FakeFs::new(cx.executor()), [], cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project, window, cx));
        cx.simulate_resize(size(px(1440.), px(900.)));
        let tool = cx.new(|cx| TestPanel::new(DockPosition::Bottom, 1, cx));
        workspace.update_in(cx, |workspace, window, cx| {
            let agent = cx.new(|cx| TestAgentPanel(cx.focus_handle()));
            workspace.add_panel(agent, window, cx);
            workspace.add_panel(tool.clone(), window, cx);
            workspace.open_panel::<TestPanel>(window, cx);
            assert!(tool.read(cx).active);
            workspace.set_agent_mode(true, window, cx);
            assert!(!tool.read(cx).active);
            workspace.toggle_dock(DockPosition::Bottom, window, cx);
        });
        cx.run_until_parked();
        assert!(tool.read_with(cx, |tool, _| tool.active));
        assert!(cx.debug_bounds("agent-tool-area-header").is_none());
        let tab = cx.debug_bounds("TAB-0").expect("single tool tab");
        let menu = cx
            .debug_bounds("agent-editor-tools")
            .expect("tool controls");
        assert!(tab.top() <= menu.center().y && tab.bottom() >= menu.center().y);
        for expanded in [true, false] {
            let expand = cx.debug_bounds("agent-tool-area-expand").expect("expand");
            cx.simulate_click(expand.center(), Modifiers::none());
            cx.run_until_parked();
            assert_eq!(
                cx.debug_bounds("agent-conversation-surface").is_none(),
                expanded
            );
        }
        let body = cx
            .debug_bounds("agent-tool-tab-TestPanel")
            .expect("tool body");
        drag(
            tab.center(),
            point(body.right() - px(12.), body.center().y),
            cx,
        );
        let tool_bounds = cx.debug_bounds("agent-tool-tab-TestPanel").expect("tool");
        let idle = cx.debug_bounds("idle-actions").expect("new split");
        assert!(idle.right() <= tool_bounds.left());
        cx.update(|_, cx| {
            cx.subscribe(&workspace, |_, event: &crate::Event, _| {
                assert!(
                    !matches!(event, crate::Event::PaneAdded(_)),
                    "resuming an initialized pane would duplicate its toolbar items"
                );
            })
            .detach();
        });
        workspace.update_in(cx, |workspace, window, cx| {
            assert_eq!(workspace.panes().len(), 2);
            assert_eq!(workspace.items_of_type::<AgentToolTab>(cx).count(), 1);
            workspace.set_agent_mode(false, window, cx);
        });
        cx.run_until_parked();
        workspace.update_in(cx, |workspace, window, cx| {
            assert!(workspace.bottom_dock.read(cx).is_open());
            assert_eq!(workspace.panes().len(), 1);
            assert!(tool.read(cx).active);
            workspace.set_agent_mode(true, window, cx);
        });
        cx.run_until_parked();
        assert_eq!(
            cx.debug_bounds("agent-tool-tab-TestPanel"),
            Some(tool_bounds)
        );
        assert_eq!(cx.debug_bounds("idle-actions"), Some(idle));
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.close_all_docks(window, cx);
            assert!(!workspace.agent_editor_open());
            assert!(workspace.bottom_dock.read(cx).is_open());
            workspace.set_agent_mode(false, window, cx);
        });
        cx.run_until_parked();
        assert!(tool.read_with(cx, |tool, _| tool.active));
    }

    #[gpui::test]
    async fn agent_workspace_tool_tabs_move_split_resize_and_restore(cx: &mut TestAppContext) {
        crate::tests::init_test(cx);
        let project = Project::test(FakeFs::new(cx.executor()), [], cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project, window, cx));
        cx.simulate_resize(size(px(1680.), px(1000.)));
        let document = cx.new(|cx| TestItem::new(cx).with_label("draft").with_dirty(true));
        let tool = cx.new(|cx| TestPanel::new(DockPosition::Bottom, 1, cx));
        let original = workspace.update_in(cx, |workspace, window, cx| {
            let agent = cx.new(|cx| TestAgentPanel(cx.focus_handle()));
            workspace.add_panel(agent, window, cx);
            workspace.add_panel(tool.clone(), window, cx);
            workspace.add_item_to_active_pane(Box::new(document.clone()), None, true, window, cx);
            workspace.active_pane().clone()
        });
        cx.run_until_parked();
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.set_agent_mode(true, window, cx);
            workspace.toggle_dock(DockPosition::Bottom, window, cx);
            workspace.focus_panel::<TestPanel>(window, cx);
        });
        cx.run_until_parked();
        let tab = workspace.read_with(cx, |workspace, cx| {
            assert_eq!(workspace.items_of_type::<AgentToolTab>(cx).count(), 1);
            assert_eq!(original.read(cx).items_len(), 2);
            assert!(!workspace.bottom_dock.read(cx).is_open());
            assert_eq!(
                workspace
                    .active_document_item(cx)
                    .map(|item| item.item_id()),
                Some(document.entity_id())
            );
            workspace.active_item(cx).expect("bottom tool").item_id()
        });
        let from = cx.debug_bounds("TAB-1").expect("tool");
        let to = cx.debug_bounds("TAB-0").expect("document");
        drag(from.center(), to.center(), cx);
        assert_eq!(
            original.read_with(cx, |pane, _| pane
                .item_for_index(0)
                .map(|item| item.item_id())),
            Some(tab)
        );

        for axis in [Axis::Horizontal, Axis::Vertical] {
            let from = cx.debug_bounds("TAB-0").expect("tool");
            let target = cx
                .debug_bounds("agent-tool-tab-TestPanel")
                .expect("panel body");
            let end = match axis {
                Axis::Horizontal => point(target.right() - px(12.), target.center().y),
                Axis::Vertical => point(target.center().x, target.bottom() - px(12.)),
            };
            drag(from.center(), end, cx);
            let before_resize = cx
                .debug_bounds("agent-tool-tab-TestPanel")
                .expect("split panel");
            let split = workspace.update_in(cx, |workspace, window, cx| {
                assert_eq!(workspace.panes().len(), 2);
                assert_eq!(workspace.items_of_type::<AgentToolTab>(cx).count(), 1);
                let split = workspace.active_pane().clone();
                assert_ne!(split, original);
                assert_eq!(split.read(cx).items_len(), 1);
                assert!(workspace.center.root.contains_pane(&split));
                assert!(matches!(&workspace.center.root, crate::Member::Axis(group) if group.axis == axis));
                workspace.resize_pane(axis, px(30.), window, cx);
                split
            });
            cx.run_until_parked();
            let resized = cx
                .debug_bounds("agent-tool-tab-TestPanel")
                .expect("resized panel");
            let growth = match axis {
                Axis::Horizontal => resized.size.width - before_resize.size.width,
                Axis::Vertical => resized.size.height - before_resize.size.height,
            };
            assert!(
                (growth - px(30.)).abs() <= px(1.),
                "resize on {axis:?} grew by {growth:?}"
            );
            workspace.update_in(cx, |workspace, window, cx| {
                workspace.toggle_editor_zoom(&crate::ToggleEditorZoom, window, cx);
            });
            cx.run_until_parked();
            let zoomed = cx
                .debug_bounds("agent-tool-tab-TestPanel")
                .expect("maximized tool");
            let padding = cx.update(|window, _| window.rem_size() * 0.5 + px(1.));
            assert_eq!(zoomed.left(), target.left() + padding);
            assert_eq!(zoomed.right(), target.right() - padding);
            assert_eq!(zoomed.bottom(), target.bottom() - padding);
            assert!(workspace.read_with(cx, |workspace, _| workspace.is_pane_maximized()));
            workspace.update_in(cx, |workspace, window, cx| {
                workspace.toggle_editor_zoom(&crate::ToggleEditorZoom, window, cx);
                workspace.set_agent_mode(false, window, cx);
            });
            cx.run_until_parked();
            workspace.update_in(cx, |workspace, window, cx| {
                assert_eq!(workspace.panes(), std::slice::from_ref(&original));
                assert_eq!(workspace.items_of_type::<AgentToolTab>(cx).count(), 0);
                assert!(!workspace.bottom_dock.read(cx).is_open());
                assert!(!tool.read(cx).active);
                assert!(document.focus_handle(cx).contains_focused(window, cx));
                assert!(workspace.active_item(cx).is_some_and(|item| item.item_id()
                    == document.entity_id()
                    && item.is_dirty(cx)));
                workspace.set_agent_mode(true, window, cx);
            });
            cx.run_until_parked();
            assert_eq!(cx.debug_bounds("agent-tool-tab-TestPanel"), Some(resized));
            workspace.update_in(cx, |workspace, window, cx| {
                assert_eq!(workspace.active_pane(), &split);
                assert_eq!(
                    workspace.active_item(cx).map(|item| item.item_id()),
                    Some(tab)
                );
                crate::move_item(&split, &original, tab, 0, true, window, cx);
            });
            cx.run_until_parked();
            assert_eq!(
                workspace.read_with(cx, |workspace, _| workspace.panes().len()),
                1
            );
        }
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.toggle_dock(DockPosition::Bottom, window, cx);
        });
        cx.run_until_parked();
        workspace.read_with(cx, |workspace, cx| {
            assert!(!workspace.agent_tool_visible());
            assert_eq!(workspace.items_of_type::<AgentToolTab>(cx).count(), 0);
            assert!(
                workspace
                    .active_item(cx)
                    .is_some_and(|item| item.is_dirty(cx))
            );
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
        assert!(cx.debug_bounds("agent-tools-right").is_none());
        assert!(cx.debug_bounds("idle-actions").is_none());
        let tool = cx
            .debug_bounds("agent-tool-tab-TestPanel")
            .expect("tool tab");
        let editor = cx.debug_bounds("agent-editor-region").expect("editor");
        assert!(tool.left() >= editor.left() && tool.right() <= editor.right());
        assert_eq!(editor.right(), px(1520.));
        let surfaces = [
            "agent-navigation-surface",
            "agent-conversation-surface",
            "agent-editor-surface",
        ]
        .map(|selector| cx.debug_bounds(selector).expect(selector));
        let [navigation, conversation, code] = surfaces;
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
        assert_eq!(code.right(), editor.right() - gap);
        for (left, right) in [(navigation, conversation), (conversation, code)] {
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
        let tab = cx
            .debug_bounds("agent-tool-tab-TestPanel")
            .expect("tool tab");
        let editor = cx.debug_bounds("agent-editor-surface").expect("editor");
        assert!(tab.left() >= editor.left() && tab.right() <= editor.right());
        assert!(cx.debug_bounds("agent-tools-right").is_none());
        assert!(cx.debug_bounds("agent-navigation-surface").is_none());
        workspace.update_in(cx, |workspace, window, cx| {
            assert!(workspace.agent_tool_visible());
            workspace.show_agent_editor(window, cx);
            assert!(workspace.agent_tool_visible());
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
