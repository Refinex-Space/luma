use crate::{DockPosition, Pane, PaneRenderContext, PanelHandle, Workspace, dock::PanelEvent};
use agent_settings::{AgentSettings, WindowLayout};
use db::kvp::KeyValueStore;
use gpui::{
    AnyWeakView, App, Context, DragMoveEvent, EntityId, Focusable, MouseButton, Render, WeakEntity,
    WeakFocusHandle, Window, deferred, relative,
};
use std::sync::Arc;
use ui::{ContextMenu, PopoverMenu, Tooltip, prelude::*};
use util::ResultExt as _;

pub(super) const AGENT_PANEL: &str = "AgentPanel";
const PROJECT_PANEL: &str = "Project Panel";
const MODE_KEY: &str = "agent_workspace_mode";

#[derive(Default)]
pub(super) struct AgentWorkspace {
    classic: Option<EditorState>,
    previous_editor: Option<EditorState>,
    requested: Option<bool>,
    navigation: Option<&'static str>,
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
    conversation: bool,
    editor: bool,
}

impl AgentWorkspace {
    fn layout(&self, width: Pixels) -> Layout {
        let editor = self.editor;
        let drawer = width < px(604.) || (editor && width < px(1176.));
        Layout {
            drawer,
            navigation: if drawer {
                self.drawer
            } else {
                !self.collapsed && !self.expanded
            },
            conversation: !editor || (!self.expanded && width >= px(850.)),
            editor,
        }
    }

    fn navigation_width(&self, width: Pixels) -> Pixels {
        let max = (width
            - if self.editor && width >= px(1176.) {
                px(850.)
            } else {
                px(390.)
            })
        .clamp(px(208.), px(420.));
        self.navigation_width
            .unwrap_or(px(236.))
            .clamp(px(208.), max)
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

    pub(super) fn agent_tool_visible(&self, window: &Window) -> bool {
        self.agent_workspace.navigation.is_some() && self.agent_navigation_visible(window)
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
            dock.read(cx)
                .panels()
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
                .navigation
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
            self.deactivate_agent_navigation(window, cx);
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

    pub fn show_agent_editor(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        if self.is_agent_mode() && (!self.agent_workspace.editor || self.agent_workspace.drawer) {
            self.agent_workspace.editor = true;
            self.agent_workspace.drawer = false;
            cx.notify();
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

    fn deactivate_agent_navigation(&self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(panel) = self
            .agent_workspace
            .navigation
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

    pub(super) fn select_agent_navigation(
        &mut self,
        name: Option<&'static str>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.agent_workspace.navigation != name {
            self.deactivate_agent_navigation(window, cx);
            self.agent_workspace.navigation = name;
            if let Some(panel) = name.and_then(|name| self.named_panel(name, cx)) {
                panel.set_active(true, window, cx);
            }
        }
        if !self.agent_navigation_visible(window) {
            self.toggle_agent_navigation(window, cx);
        }
        cx.notify();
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
        } else if matches!(event, PanelEvent::Activate | PanelEvent::ZoomIn) {
            self.select_agent_navigation(Some(name), window, cx);
        } else if matches!(event, PanelEvent::Close)
            && self.agent_workspace.navigation == Some(name)
        {
            self.select_agent_navigation(None, window, cx);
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
                .right(px(-3.))
                .w(px(6.))
                .cursor_col_resize()
                .hover(|style| style.bg(cx.theme().colors().border_focused.opacity(0.55)))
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

    fn render_agent_navigation(&self, window: &mut Window, cx: &mut Context<Self>) -> gpui::Div {
        let state = &self.agent_workspace;
        let layout = state.layout(window.viewport_size().width);
        let threads = self
            .multi_workspace()
            .and_then(|multi| multi.upgrade())
            .and_then(|multi| multi.read(cx).sidebar().map(|sidebar| sidebar.to_any()));
        let selected = state
            .navigation
            .or_else(|| threads.is_none().then_some(PROJECT_PANEL));
        let selected_panel = selected.and_then(|name| self.named_panel(name, cx));
        let content = selected_panel
            .as_ref()
            .map(|panel| panel.to_any())
            .or(threads);
        let tab = |id: &'static str, name, icon, title: &'static str| {
            let active = selected == name;
            v_flex()
                .h_full()
                .justify_center()
                .border_b_2()
                .border_color(if active {
                    cx.theme().colors().icon_accent
                } else {
                    gpui::transparent_black()
                })
                .child(
                    Button::new(id, title)
                        .start_icon(Icon::new(icon).size(IconSize::Small))
                        .tab_index(0isize)
                        .color(if active { Color::Default } else { Color::Muted })
                        .on_click(cx.listener(move |workspace, _, window, cx| {
                            workspace.select_agent_navigation(name, window, cx);
                        })),
                )
        };
        let menu = {
            let workspace = cx.weak_entity();
            PopoverMenu::new("agent-navigation-menu")
                .trigger_with_tooltip(
                    IconButton::new("agent-more-tools", IconName::Ellipsis)
                        .tab_index(0isize)
                        .aria_label(ui::t("Tool Windows")),
                    Tooltip::text(ui::t("Tool Windows")),
                )
                .menu(move |window, cx| {
                    let workspace = workspace.upgrade()?;
                    Some(ContextMenu::build(
                        window,
                        cx,
                        move |mut menu, window, cx| {
                            for dock in workspace.read(cx).all_docks() {
                                let dock = dock.read(cx);
                                if dock.position() == DockPosition::Bottom {
                                    continue;
                                }
                                for panel in dock.panels() {
                                    if !matches!(
                                        panel.persistent_name(),
                                        AGENT_PANEL | PROJECT_PANEL
                                    ) && panel.enabled(cx)
                                    {
                                        let label = panel
                                            .icon_tooltip(window, cx)
                                            .unwrap_or_else(|| panel.persistent_name());
                                        menu = menu.action(label, panel.toggle_action(window, cx));
                                    }
                                }
                            }
                            menu.separator().action(
                                ui::t("Project Search"),
                                Box::new(crate::DeploySearch::default()),
                            )
                        },
                    ))
                })
        };
        let colors = cx.theme().colors();
        let header = h_flex()
            .w_full()
            .h(px(40.))
            .flex_none()
            .px_2()
            .gap_1()
            .border_b_1()
            .border_color(colors.border_variant)
            .child(tab(
                "agent-threads",
                None,
                IconName::Thread,
                ui::t("Threads"),
            ))
            .child(tab(
                "agent-files",
                Some(PROJECT_PANEL),
                IconName::FileTree,
                ui::t("Files"),
            ))
            .child(div().flex_1())
            .child(menu);
        let width = state.navigation_width(window.viewport_size().width);
        let background = colors.panel_background;
        let border = colors.border;
        let mut nav = v_flex()
            .relative()
            .h_full()
            .w(width)
            .flex_none()
            .border_r_1()
            .border_color(border)
            .bg(background)
            .child(header)
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .overflow_hidden()
                    .children(content),
            );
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
            state.navigation_width(width)
        } else {
            px(0.)
        };
        let fraction = state.split_fraction(width - nav_width);
        let colors = cx.theme().colors();
        let border = colors.border;
        let background = colors.editor_background;
        let header_background = colors.panel_background;
        let mut row = h_flex()
            .relative()
            .flex_1()
            .min_h_0()
            .w_full()
            .overflow_hidden()
            .bg(background)
            .when(layout.drawer && layout.navigation, |row| {
                row.on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, window, cx| {
                    if event.keystroke.key == "escape" && !event.keystroke.modifiers.modified() {
                        this.toggle_agent_navigation(window, cx);
                        cx.stop_propagation();
                    }
                }))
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
            row = row.child(self.render_agent_navigation(window, cx));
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
                            .border_r_1()
                            .border_color(border)
                            .child(self.agent_splitter(Splitter::Conversation, cx))
                    })
                    .when(!layout.editor, |area| area.flex_1())
                    .child(div().size_full().overflow_hidden().child(panel.to_any())),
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
                .h(px(40.))
                .w_full()
                .gap_1()
                .bg(header_background)
                .border_b_1()
                .border_color(border)
                .when(!layout.conversation, |row| {
                    row.child(
                        Button::new("agent-back", ui::t("Back to Conversation"))
                            .start_icon(Icon::new(IconName::ArrowLeft).size(IconSize::Small))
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
                        .tab_index(0isize)
                        .aria_label(ui::t("Hide Editor"))
                        .tooltip(Tooltip::text(ui::t("Hide Editor")))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.focus_agent_conversation(window, cx)
                        })),
                );
            work = work.child(
                v_flex().flex_1().min_w_0().h_full().child(controls).child(
                    div()
                        .flex_1()
                        .min_h_0()
                        .w_full()
                        .child(self.render_center(render_cx, window, cx)),
                ),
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
                .child(self.render_agent_navigation(window, cx));
        }
        v_flex()
            .size_full()
            .child(row)
            .child(div().w_full().children(self.render_dock(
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
    fn responsive_layout_preserves_explicit_choices() {
        let mut state = AgentWorkspace::default();
        assert!(state.layout(px(800.)).navigation);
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
