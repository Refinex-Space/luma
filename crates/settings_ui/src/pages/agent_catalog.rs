use editor::{Editor, EditorEvent};
use gpui::{
    Entity, Focusable as _, PromptButton, PromptLevel, Role, ScrollHandle, Subscription, prelude::*,
};
use settings::ToolPermissionMode;
use ui::{Divider, Tooltip, prelude::*};

use crate::{SettingsWindow, components::text_field_a11y_state};

#[derive(Clone, Copy, PartialEq)]
pub(crate) enum AgentCatalogKind {
    Skills,
    McpServers,
    ExternalAgents,
    ToolPermissions,
}

impl AgentCatalogKind {
    pub(crate) fn icon(self) -> IconName {
        match self {
            Self::Skills => IconName::AgentSkill,
            Self::McpServers => IconName::AgentMcp,
            Self::ExternalAgents => IconName::AgentPlugin,
            Self::ToolPermissions => IconName::AgentShield,
        }
    }

    fn placeholder(self) -> &'static str {
        match self {
            Self::Skills => ui::t("Search skills…"),
            Self::McpServers => ui::t("Search MCP servers…"),
            Self::ExternalAgents => ui::t("Search agents..."),
            Self::ToolPermissions => ui::t("Search tools…"),
        }
    }

    fn filters(self) -> &'static [Filter] {
        match self {
            Self::Skills => &[Filter::All, Filter::Model, Filter::Manual, Filter::Warnings],
            Self::McpServers => &[
                Filter::All,
                Filter::Enabled,
                Filter::Disabled,
                Filter::NeedsAttention,
            ],
            Self::ExternalAgents => &[Filter::All, Filter::Registry, Filter::Custom],
            Self::ToolPermissions => &[
                Filter::All,
                Filter::Permission(ToolPermissionMode::Confirm),
                Filter::Permission(ToolPermissionMode::Allow),
                Filter::Permission(ToolPermissionMode::Deny),
                Filter::Invalid,
            ],
        }
    }
}

#[derive(Clone, Copy, Default, PartialEq)]
pub(super) enum Filter {
    #[default]
    All,
    Model,
    Manual,
    Warnings,
    Enabled,
    Disabled,
    NeedsAttention,
    Registry,
    Custom,
    Permission(ToolPermissionMode),
    Invalid,
}

impl Filter {
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::All => ui::t("All"),
            Self::Model => ui::t("Model access"),
            Self::Manual => ui::t("Manual only"),
            Self::Warnings => ui::t("Warnings"),
            Self::Enabled => ui::t("Enabled"),
            Self::Disabled => ui::t("Disabled"),
            Self::NeedsAttention => ui::t("Needs attention"),
            Self::Registry => ui::t("ACP Registry"),
            Self::Custom => ui::t("Custom"),
            Self::Permission(mode) => {
                ui::t(super::tool_permissions_setup::mode_display_label(mode))
            }
            Self::Invalid => ui::t("Invalid rules"),
        }
    }
}

#[derive(Default)]
pub(super) struct CatalogQuery {
    pub(super) filter: Filter,
    pub(super) text: String,
}

impl CatalogQuery {
    pub(super) fn matches(&self, fields: &[&str]) -> bool {
        self.text.split_whitespace().all(|word| {
            fields
                .iter()
                .any(|field| field.to_lowercase().contains(word))
        })
    }

    pub(super) fn includes(&self, filter: Filter) -> bool {
        self.filter == Filter::All || self.filter == filter
    }
}

pub(crate) struct AgentCatalog {
    kind: AgentCatalogKind,
    pub(crate) search: Entity<Editor>,
    filter: Filter,
    _subscriptions: Vec<Subscription>,
}

impl SettingsWindow {
    pub(super) fn catalog_query(&self, cx: &App) -> CatalogQuery {
        self.sub_page_stack
            .last()
            .and_then(|page| page.catalog.as_ref())
            .map(|catalog| CatalogQuery {
                text: catalog.search.read(cx).text(cx).to_lowercase(),
                filter: catalog.filter,
            })
            .unwrap_or_default()
    }

    fn select_filter(&mut self, filter: Filter, cx: &mut Context<Self>) {
        if let Some(page) = self.sub_page_stack.last_mut()
            && let Some(catalog) = page.catalog.as_mut()
        {
            catalog.filter = filter;
            page.scroll_handle.set_offset(Default::default());
            cx.notify();
        }
    }

    fn clear_catalog_search(&self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(catalog) = self
            .sub_page_stack
            .last()
            .and_then(|page| page.catalog.as_ref())
        {
            catalog
                .search
                .update(cx, |editor, cx| editor.set_text("", window, cx));
            catalog.search.focus_handle(cx).focus(window, cx);
        }
    }
}

impl AgentCatalog {
    pub(crate) fn new(
        kind: AgentCatalogKind,
        settings: &SettingsWindow,
        scroll_handle: &ScrollHandle,
        window: &mut Window,
        cx: &mut Context<SettingsWindow>,
    ) -> Self {
        let search = cx.new(|cx| {
            let mut editor = Editor::single_line(window, cx);
            editor.set_placeholder_text(kind.placeholder(), window, cx);
            editor
        });
        let scroll_handle = scroll_handle.clone();
        let mut subscriptions =
            vec![cx.subscribe(&search, move |_, _, event: &EditorEvent, cx| {
                if matches!(event, EditorEvent::BufferEdited) {
                    scroll_handle.set_offset(Default::default());
                    cx.notify();
                }
            })];
        if let Some(project) = settings.active_project(cx) {
            match kind {
                AgentCatalogKind::McpServers => {
                    let store = project.read(cx).context_server_store();
                    subscriptions.push(cx.observe(&store, |_, _, cx| cx.notify()));
                }
                AgentCatalogKind::ExternalAgents => {
                    let store = project.read(cx).agent_server_store().clone();
                    subscriptions.push(
                        cx.subscribe(&store, |_, _, _: &project::AgentServersUpdated, cx| {
                            cx.notify()
                        }),
                    );
                }
                _ => {}
            }
        }
        Self {
            kind,
            search,
            filter: Filter::All,
            _subscriptions: subscriptions,
        }
    }

    pub(crate) fn toolbar(
        &self,
        window: &mut Window,
        cx: &mut Context<SettingsWindow>,
    ) -> impl IntoElement {
        let focus = self.search.focus_handle(cx).tab_index(0).tab_stop(true);
        let (value, text_runs) =
            text_field_a11y_state("agent-catalog-search", &self.search, window, cx);
        let colors = cx.theme().colors();
        let search =
            h_flex()
                .id("agent-catalog-search")
                .debug_selector(|| "agent-catalog-search".into())
                .role(Role::SearchInput)
                .aria_label(self.kind.placeholder())
                .aria_value(value)
                .a11y_synthetic_children(text_runs)
                .track_focus(&focus)
                .h_7()
                .min_w_0()
                .flex_basis(rems(11.))
                .flex_grow_1()
                .max_w(rems(16.))
                .pl_2()
                .pr_1()
                .gap_1p5()
                .rounded(px(7.))
                .bg(colors.element_background.opacity(0.55))
                .border_1()
                .border_color(colors.border_variant)
                .focus(|style| style.border_color(colors.border_focused))
                .child(
                    Icon::new(IconName::MagnifyingGlass)
                        .size(IconSize::Small)
                        .color(Color::Muted),
                )
                .child(div().min_w_0().flex_1().child(self.search.clone()))
                .when(!self.search.read(cx).is_empty(cx), |this| {
                    this.child(
                        IconButton::new("clear-catalog-search", IconName::Close)
                            .aria_label(ui::t("Clear search"))
                            .tooltip(Tooltip::text(ui::t("Clear search")))
                            .tab_index(0_isize)
                            .icon_size(IconSize::Small)
                            .icon_color(Color::Muted)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.clear_catalog_search(window, cx)
                            })),
                    )
                });

        h_flex()
            .w_full()
            .min_w_0()
            .px_8()
            .flex_wrap()
            .justify_between()
            .gap_2()
            .child(
                h_flex().min_w_0().flex_wrap().gap_1().children(
                    self.kind
                        .filters()
                        .iter()
                        .copied()
                        .enumerate()
                        .map(|(index, filter)| {
                            let button =
                                Button::new(("agent-catalog-filter", index), filter.label())
                                    .tab_index(0_isize)
                                    .size(ButtonSize::Medium)
                                    .label_size(LabelSize::Small)
                                    .color(Color::Muted)
                                    .toggle_state(self.filter == filter)
                                    .selected_style(ButtonStyle::Filled)
                                    .selected_label_color(Color::Default)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.select_filter(filter, cx)
                                    }));
                            div()
                                .debug_selector(|| format!("catalog-filter-{index}"))
                                .child(button)
                        }),
                ),
            )
            .child(search)
    }
}

pub(super) fn icon_tile(icon: Icon, color: Color, cx: &App) -> Div {
    h_flex()
        .size_7()
        .flex_none()
        .justify_center()
        .rounded(px(8.))
        .bg(color.color(cx).opacity(0.12))
        .child(icon.size(IconSize::Medium).color(color))
}

pub(super) fn row(
    id: impl Into<ElementId>,
    icon: Div,
    title: impl Into<SharedString>,
    details: impl IntoElement,
    actions: impl IntoElement,
    cx: &App,
) -> gpui::Stateful<Div> {
    let title = title.into();
    h_flex()
        .id(id)
        .w_full()
        .min_w_0()
        .rounded(px(8.))
        .gap_2p5()
        .px_2()
        .py_2()
        .hover(|style| style.bg(cx.theme().colors().element_hover.opacity(0.4)))
        .child(icon)
        .child(
            v_flex()
                .min_w_0()
                .flex_1()
                .gap_0p5()
                .child(
                    div()
                        .id("item-title")
                        .min_w_0()
                        .child(
                            Label::new(title.clone())
                                .weight(gpui::FontWeight::MEDIUM)
                                .truncate(),
                        )
                        .tooltip(Tooltip::text(title)),
                )
                .child(details),
        )
        .child(actions)
}

pub(super) fn badge(label: impl Into<SharedString>, color: Color, cx: &App) -> Div {
    h_flex()
        .px_1p5()
        .py_0p5()
        .rounded(px(5.))
        .bg(color.color(cx).opacity(0.1))
        .child(Label::new(label).size(LabelSize::XSmall).color(color))
}

pub(super) fn heading(title: impl Into<SharedString>, count: usize) -> Div {
    h_flex()
        .w_full()
        .min_w_0()
        .gap_2()
        .child(
            Label::new(title)
                .weight(gpui::FontWeight::MEDIUM)
                .truncate(),
        )
        .child(
            Label::new(count.to_string())
                .size(LabelSize::Small)
                .color(Color::Muted),
        )
}

pub(super) fn panel(cx: &App) -> Div {
    v_flex()
        .w_full()
        .min_w_0()
        .rounded(px(12.))
        .border_1()
        .border_color(cx.theme().colors().border_variant)
        .bg(cx.theme().colors().surface_background.opacity(0.5))
}

pub(super) fn group(title: &'static str, rows: Vec<AnyElement>, cx: &App) -> Div {
    v_flex()
        .gap_2()
        .w_full()
        .min_w_0()
        .child(heading(title, rows.len()))
        .child(
            panel(cx)
                .px_1()
                .py_1()
                .children(itertools::intersperse_with(rows, || {
                    div()
                        .mx_2()
                        .child(Divider::horizontal().color(ui::DividerColor::BorderFaded))
                        .into_any_element()
                })),
        )
}

pub(super) fn empty(icon: IconName, label: impl Into<SharedString>, cx: &App) -> Div {
    panel(cx)
        .items_center()
        .py_8()
        .px_4()
        .gap_2()
        .child(icon_tile(Icon::new(icon), Color::Muted, cx))
        .child(
            Label::new(label)
                .size(LabelSize::Small)
                .color(Color::Muted)
                .text_center(),
        )
}

pub(super) fn no_matches(message: &'static str, cx: &mut Context<SettingsWindow>) -> Div {
    empty(IconName::MagnifyingGlass, message, cx).child(
        div()
            .debug_selector(|| "clear-catalog-filters".into())
            .child(
                Button::new("clear-catalog-filters", ui::t("Clear Search and Filters"))
                    .size(ButtonSize::Medium)
                    .style(ButtonStyle::OutlinedGhost)
                    .tab_index(0_isize)
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.select_filter(Filter::All, cx);
                        this.clear_catalog_search(window, cx);
                    })),
            ),
    )
}

pub(super) fn confirm_removal(
    title: &str,
    detail: &str,
    action: &'static str,
    window: &mut Window,
    cx: &mut App,
    remove: impl FnOnce(&mut App) + 'static,
) {
    let answer = window.prompt(
        PromptLevel::Warning,
        title,
        Some(detail),
        &[
            PromptButton::new(action),
            PromptButton::cancel(ui::t("Cancel")),
        ],
        cx,
    );
    cx.spawn(async move |cx| {
        if answer.await == Ok(0) {
            cx.update(remove);
        }
    })
    .detach();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_matches_each_word_across_fields_including_chinese() {
        let query = CatalogQuery {
            text: "  pair  代码 ".into(),
            ..Default::default()
        };
        assert!(query.matches(&["Pair-programming", "代码审查"]));
        assert!(!query.matches(&["Pair-programming", "Write tests"]));
        assert!(CatalogQuery::default().matches(&[]));
    }
}
