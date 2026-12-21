use super::{AGENT_PANEL, PROJECT_PANEL};
use crate::{
    Item, ItemHandle, Pane, PanelHandle, Workspace,
    pane_group::{Member, PaneAxis},
};
use gpui::{
    App, Context, Entity, EventEmitter, FocusHandle, Focusable, Render, WeakEntity, Window,
};
use std::sync::Arc;
use ui::prelude::*;

pub(crate) struct AgentToolTab {
    panel: Arc<dyn PanelHandle>,
    title: &'static str,
    icon: IconName,
}

pub(super) fn panel_presentation(
    panel: &dyn PanelHandle,
    window: &Window,
    cx: &App,
) -> (&'static str, IconName) {
    if panel.persistent_name() == PROJECT_PANEL {
        return (ui::t("Files"), IconName::FileTree);
    }
    let fallback = match panel.persistent_name() {
        "TerminalPanel" => (ui::t("Terminal Panel"), IconName::TerminalAlt),
        "DebugPanel" => (ui::t("Debug Panel"), IconName::Debug),
        "GitPanel" => (ui::t("Git Panel"), IconName::GitBranch),
        "GitLogPanel" => (ui::t("Git Log"), IconName::GitGraph),
        "Outline Panel" => (ui::t("Outline Panel"), IconName::ListTree),
        "DatabasePanel" => (ui::t("Database"), IconName::Database),
        name => (name, IconName::Blocks),
    };
    (
        panel.icon_tooltip(window, cx).unwrap_or(fallback.0),
        panel.icon(window, cx).unwrap_or(fallback.1),
    )
}

impl EventEmitter<()> for AgentToolTab {}

impl Focusable for AgentToolTab {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.panel.activation_focus_handle(cx)
    }
}

impl Render for AgentToolTab {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .debug_selector(|| format!("agent-tool-tab-{}", self.panel.persistent_name()))
            .size_full()
            .overflow_hidden()
            .bg(cx.theme().colors().editor_background)
            .child(self.panel.to_any())
    }
}

impl Item for AgentToolTab {
    type Event = ();

    fn tab_content_text(&self, _: usize, _: &App) -> SharedString {
        self.title.into()
    }

    fn tab_icon(&self, _: &Window, _: &App) -> Option<Icon> {
        Some(Icon::new(self.icon))
    }

    fn show_toolbar(&self) -> bool {
        false
    }

    fn include_in_nav_history() -> bool {
        false
    }
}

impl Workspace {
    pub fn agent_panel_tab_active(&self, name: &str, cx: &App) -> bool {
        self.agent_editor_open()
            && self.agent_workspace.tools.visible.iter().any(|panel| {
                panel.persistent_name() == name
                    && self
                        .all_docks()
                        .iter()
                        .any(|dock| dock.read(cx).panel_for_id(panel.panel_id()).is_some())
            })
    }

    /// Tool tabs have no document of their own. The outline follows the last
    /// document while keyboard and close actions still target the selected tab.
    pub fn active_document_item(&self, cx: &App) -> Option<Box<dyn ItemHandle>> {
        let active = self.active_item(cx)?;
        if !self.is_agent_mode() || active.downcast::<AgentToolTab>().is_none() {
            return Some(active);
        }
        let history = self.recently_activated_items(cx);
        self.items(cx)
            .filter(|item| item.downcast::<AgentToolTab>().is_none())
            .max_by_key(|item| history.get(&item.item_id()))
            .cloned()
    }
}

#[derive(Default)]
pub(super) struct ToolTabs {
    visible: Vec<Arc<dyn PanelHandle>>,
    suspended: Vec<SuspendedTab>,
    last_bottom: Option<&'static str>,
}

struct SuspendedTab {
    pane: WeakEntity<Pane>,
    index: usize,
    pinned: bool,
    item: Entity<AgentToolTab>,
}

impl Workspace {
    fn agent_tool_tab(&self, name: &str, cx: &App) -> Option<(Entity<Pane>, Entity<AgentToolTab>)> {
        self.panes().iter().find_map(|pane| {
            pane.read(cx)
                .items_of_type::<AgentToolTab>()
                .find(|tab| tab.read(cx).panel.persistent_name() == name)
                .map(|tab| (pane.clone(), tab))
        })
    }

    pub(crate) fn agent_tool_visible(&self) -> bool {
        self.agent_editor_open() && !self.agent_workspace.tools.visible.is_empty()
    }

    pub(super) fn set_classic_tools_active(&self, active: bool, window: &mut Window, cx: &mut App) {
        for dock in self.all_docks() {
            if let Some(panel) = dock.read(cx).visible_panel().cloned()
                && panel.persistent_name() != AGENT_PANEL
                && panel.enabled(cx)
            {
                panel.set_active(active, window, cx);
            }
        }
    }

    pub(crate) fn sync_agent_tool_activity(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let mut visible = Vec::new();
        if self.agent_editor_open() {
            for pane in self.panes() {
                if self
                    .maximized_pane
                    .as_ref()
                    .is_some_and(|maximized| maximized.entity_id() != pane.entity_id())
                {
                    continue;
                }
                if let Some(tab) = pane
                    .read(cx)
                    .active_item()
                    .and_then(|item| item.downcast::<AgentToolTab>())
                {
                    visible.push(tab.read(cx).panel.clone());
                }
            }
        }
        let previous = &self.agent_workspace.tools.visible;
        for panel in previous {
            if !visible
                .iter()
                .any(|tool| tool.panel_id() == panel.panel_id())
            {
                if panel.is_zoomed(window, cx) {
                    panel.set_zoomed(false, window, cx);
                }
                panel.set_active(false, window, cx);
            }
        }
        for panel in &visible {
            if !previous
                .iter()
                .any(|tool| tool.panel_id() == panel.panel_id())
            {
                panel.set_active(true, window, cx);
            }
        }
        if !previous
            .iter()
            .map(|panel| panel.panel_id())
            .eq(visible.iter().map(|panel| panel.panel_id()))
        {
            self.agent_workspace.tools.visible = visible;
            self.refresh_agent_tool_rows(cx);
            cx.notify();
        }
    }

    pub(super) fn open_agent_tool(
        &mut self,
        name: &'static str,
        focus: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(panel) = self.named_panel(name, cx) else {
            return;
        };
        if name == AGENT_PANEL || !self.is_agent_mode() || !self.owns_window_chrome() {
            return;
        }
        if self
            .bottom_dock
            .read(cx)
            .panel_for_id(panel.panel_id())
            .is_some()
        {
            self.agent_workspace.tools.last_bottom = Some(name);
        }
        if let Some((pane, tab)) = self.agent_tool_tab(name, cx) {
            if self
                .maximized_pane
                .as_ref()
                .is_some_and(|maximized| maximized.entity_id() != pane.entity_id())
            {
                self.maximized_pane = None;
            }
            pane.update(cx, |pane, cx| {
                if let Some(index) = pane.index_for_item(&tab) {
                    pane.activate_item(index, true, focus, window, cx);
                }
            });
        } else {
            let (title, icon) = panel_presentation(panel.as_ref(), window, cx);
            let tab = cx.new(|_| AgentToolTab { panel, title, icon });
            self.active_pane.update(cx, |pane, cx| {
                pane.add_item(Box::new(tab), true, focus, None, window, cx);
            });
        }
        self.show_agent_editor(window, cx);
    }

    pub(crate) fn close_agent_tool(
        &mut self,
        name: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((pane, tab)) = self.agent_tool_tab(name, cx) else {
            return;
        };
        let focus = self.agent_editor_open() && self.active_pane == pane;
        pane.update(cx, |pane, cx| {
            pane.remove_item(tab.entity_id(), focus, true, window, cx);
        });
        self.sync_agent_tool_activity(window, cx);
    }

    pub(crate) fn close_focused_agent_tool(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(name) = self
            .agent_workspace
            .tools
            .visible
            .iter()
            .find(|panel| panel.panel_focus_handle(cx).contains_focused(window, cx))
            .map(|panel| panel.persistent_name())
        else {
            return false;
        };
        self.close_agent_tool(name, window, cx);
        true
    }

    pub(super) fn toggle_agent_tool(
        &mut self,
        name: &'static str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.is_agent_mode() || !self.owns_window_chrome() {
            return;
        }
        if self.agent_panel_tab_active(name, cx)
            && self
                .active_item(cx)
                .and_then(|item| item.downcast::<AgentToolTab>())
                .is_some_and(|tab| tab.read(cx).panel.persistent_name() == name)
        {
            self.close_agent_tool(name, window, cx);
        } else {
            self.open_agent_tool(name, true, window, cx);
        }
    }

    pub(crate) fn toggle_agent_bottom_tool(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let dock = self.bottom_dock.read(cx);
        let active = self
            .active_item(cx)
            .and_then(|item| item.downcast::<AgentToolTab>())
            .and_then(|tab| dock.panel_for_id(tab.read(cx).panel.panel_id()));
        let last = self.agent_workspace.tools.last_bottom;
        let panel = active
            .or_else(|| {
                dock.panels()
                    .find(|panel| Some(panel.persistent_name()) == last && panel.enabled(cx))
            })
            .or_else(|| dock.active_panel().filter(|panel| panel.enabled(cx)))
            .or_else(|| dock.panels().find(|panel| panel.enabled(cx)));
        if let Some(name) = panel.map(|panel| panel.persistent_name()) {
            self.toggle_agent_tool(name, window, cx);
        }
    }

    pub(crate) fn forget_agent_tool(
        &mut self,
        name: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.is_agent_mode() {
            self.close_agent_tool(name, window, cx);
        }
        self.agent_workspace
            .tools
            .suspended
            .retain(|tab| tab.item.read(cx).panel.persistent_name() != name);
    }

    pub(crate) fn close_disabled_agent_tools(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let disabled = self
            .items_of_type::<AgentToolTab>(cx)
            .filter_map(|tab| {
                let panel = &tab.read(cx).panel;
                (!panel.enabled(cx)).then(|| panel.persistent_name())
            })
            .collect::<Vec<_>>();
        for name in disabled {
            self.close_agent_tool(name, window, cx);
        }
    }

    pub(super) fn suspend_agent_tools(
        &mut self,
        classic: &super::EditorState,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut suspended = Vec::new();
        let mut empty_panes = Vec::new();
        for pane in self.panes() {
            let state = pane.read(cx);
            let start = suspended.len();
            for (index, item) in state.items().enumerate() {
                if let Some(item) = item.downcast::<AgentToolTab>() {
                    suspended.push(SuspendedTab {
                        pane: pane.downgrade(),
                        index,
                        pinned: index < state.pinned_count(),
                        item,
                    });
                }
            }
            if suspended.len() - start == state.items_len()
                && !classic
                    .panes
                    .iter()
                    .any(|selection| selection.pane.entity_id() == pane.entity_id())
            {
                empty_panes.push(pane.clone());
            }
        }
        for tab in suspended.iter().rev() {
            if let Some(pane) = tab.pane.upgrade() {
                pane.update(cx, |pane, cx| {
                    pane.remove_item(tab.item.entity_id(), false, false, window, cx);
                });
            }
        }
        self.sync_agent_tool_activity(window, cx);
        for pane in empty_panes {
            if self.panes().len() > 1 {
                self.remove_pane(pane, None, window, cx);
            }
        }
        self.agent_workspace.tools.suspended = suspended;
    }

    pub(super) fn resume_agent_tools(
        &mut self,
        previous: &super::EditorState,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let tools = std::mem::take(&mut self.agent_workspace.tools.suspended);
        if let Some(layout) = &previous.layout
            && self
                .panes()
                .iter()
                .all(|pane| layout.root.contains_pane(pane))
            && layout.panes().iter().all(|pane| {
                self.panes().contains(pane)
                    || previous.panes.iter().any(|selection| {
                        selection.pane.entity_id() == pane.entity_id() && selection.active.is_none()
                    })
                    || tools.iter().any(|tab| {
                        tab.pane.entity_id() == pane.entity_id()
                            && tab.item.read(cx).panel.enabled(cx)
                    })
            })
        {
            for pane in layout.panes() {
                if !self.panes.contains(pane) {
                    // The pane still owns its subscriptions and toolbar. PaneAdded
                    // would initialize every toolbar item a second time.
                    self.panes.push(pane.clone());
                }
            }
        }
        for tab in tools {
            let panel = &tab.item.read(cx).panel;
            if !self
                .named_panel(panel.persistent_name(), cx)
                .is_some_and(|registered| registered.panel_id() == panel.panel_id())
            {
                continue;
            }
            let pane = tab
                .pane
                .upgrade()
                .filter(|pane| self.panes.contains(pane))
                .unwrap_or_else(|| self.active_pane.clone());
            pane.update(cx, |pane, cx| {
                let index = if tab.pinned {
                    tab.index.min(pane.pinned_count())
                } else {
                    tab.index.max(pane.pinned_count())
                };
                pane.add_item(Box::new(tab.item), false, false, Some(index), window, cx);
                if tab.pinned {
                    pane.set_pinned_count(pane.pinned_count() + 1);
                }
            });
        }
    }

    pub(crate) fn discard_layout_containing(&mut self, pane: &Entity<Pane>) {
        let state = &mut self.agent_workspace;
        if let Some(snapshot) = state.classic.as_mut().or(state.previous_editor.as_mut())
            && snapshot
                .layout
                .as_ref()
                .is_some_and(|layout| layout.root.contains_pane(pane))
        {
            snapshot.layout = None;
        }
    }
}

// A plain PaneGroup clone shares the live splitter sizes. Removing or resizing
// a tool split must not change the saved proportions of the other layout.
pub(super) fn copy_layout(member: &Member) -> Member {
    match member {
        Member::Pane(pane) => Member::Pane(pane.clone()),
        Member::Axis(axis) => Member::Axis(PaneAxis::load(
            axis.axis,
            axis.members.iter().map(copy_layout).collect(),
            Some(axis.flexes.lock().clone()),
        )),
    }
}
