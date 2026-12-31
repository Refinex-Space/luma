use gpui::{AnyElement, ScrollHandle};
use smallvec::SmallVec;

use crate::Tab;
use crate::prelude::*;

pub fn tool_window_header(label: impl Into<SharedString>, cx: &App) -> gpui::Stateful<Div> {
    h_flex()
        .id("tool-window-header")
        .role(gpui::Role::Toolbar)
        .aria_label(label.into())
        .tab_group()
        .flex_none()
        .w_full()
        .h(Tab::container_height(cx))
        .pl_2()
        .pr_1p5()
        .gap_0p5()
        .border_b_1()
        .border_color(cx.theme().colors().border_variant)
}

#[derive(IntoElement, RegisterComponent)]
pub struct TabBar {
    id: ElementId,
    start_children: SmallVec<[AnyElement; 2]>,
    children: SmallVec<[AnyElement; 2]>,
    end_children: SmallVec<[AnyElement; 2]>,
    scroll_handle: Option<ScrollHandle>,
    background: Option<gpui::Hsla>,
}

impl TabBar {
    pub fn new(id: impl Into<ElementId>) -> Self {
        Self {
            id: id.into(),
            start_children: SmallVec::new(),
            children: SmallVec::new(),
            end_children: SmallVec::new(),
            scroll_handle: None,
            background: None,
        }
    }

    pub fn background(mut self, color: Option<gpui::Hsla>) -> Self {
        self.background = color;
        self
    }

    pub fn track_scroll(mut self, scroll_handle: &ScrollHandle) -> Self {
        self.scroll_handle = Some(scroll_handle.clone());
        self
    }

    pub fn start_children_mut(&mut self) -> &mut SmallVec<[AnyElement; 2]> {
        &mut self.start_children
    }

    pub fn start_child(mut self, start_child: impl IntoElement) -> Self
    where
        Self: Sized,
    {
        self.start_children_mut()
            .push(start_child.into_element().into_any());
        self
    }

    pub fn start_children(
        mut self,
        start_children: impl IntoIterator<Item = impl IntoElement>,
    ) -> Self
    where
        Self: Sized,
    {
        self.start_children_mut().extend(
            start_children
                .into_iter()
                .map(|child| child.into_any_element()),
        );
        self
    }

    pub fn end_children_mut(&mut self) -> &mut SmallVec<[AnyElement; 2]> {
        &mut self.end_children
    }

    pub fn end_child(mut self, end_child: impl IntoElement) -> Self
    where
        Self: Sized,
    {
        self.end_children_mut()
            .push(end_child.into_element().into_any());
        self
    }

    pub fn end_children(mut self, end_children: impl IntoIterator<Item = impl IntoElement>) -> Self
    where
        Self: Sized,
    {
        self.end_children_mut().extend(
            end_children
                .into_iter()
                .map(|child| child.into_any_element()),
        );
        self
    }
}

impl ParentElement for TabBar {
    fn extend(&mut self, elements: impl IntoIterator<Item = AnyElement>) {
        self.children.extend(elements)
    }
}

impl RenderOnce for TabBar {
    fn render(self, _: &mut Window, cx: &mut App) -> impl IntoElement {
        div()
            .id(self.id)
            .group("tab_bar")
            .flex()
            .flex_none()
            .w_full()
            .h(Tab::container_height(cx))
            .bg(self
                .background
                .unwrap_or(cx.theme().colors().tab_bar_background))
            .when(!self.start_children.is_empty(), |this| {
                this.child(
                    h_flex()
                        .flex_none()
                        .gap(DynamicSpacing::Base04.rems(cx))
                        .px(DynamicSpacing::Base06.rems(cx))
                        .border_b_1()
                        .border_color(cx.theme().colors().border_variant)
                        .children(self.start_children),
                )
            })
            .child(
                div()
                    .relative()
                    .flex_1()
                    .h_full()
                    .overflow_x_hidden()
                    .child(
                        div()
                            .absolute()
                            .top_0()
                            .left_0()
                            .size_full()
                            .border_b_1()
                            .border_color(cx.theme().colors().border_variant),
                    )
                    .child(
                        h_flex()
                            .id("tabs")
                            .flex_grow_1()
                            .overflow_x_scroll()
                            .when_some(self.scroll_handle, |cx, scroll_handle| {
                                cx.track_scroll(&scroll_handle)
                            })
                            .children(self.children),
                    ),
            )
            .when(!self.end_children.is_empty(), |this| {
                this.child(
                    h_flex()
                        .flex_none()
                        .gap(DynamicSpacing::Base04.rems(cx))
                        .px(DynamicSpacing::Base06.rems(cx))
                        .border_color(cx.theme().colors().border_variant)
                        .border_b_1()
                        .children(self.end_children),
                )
            })
    }
}

impl Component for TabBar {
    fn scope() -> ComponentScope {
        ComponentScope::Navigation
    }

    fn name() -> &'static str {
        "TabBar"
    }

    fn description() -> &'static str {
        "A horizontal bar containing tabs for navigation between different views \
        or sections."
    }

    fn preview(_window: &mut Window, _cx: &mut App) -> AnyElement {
        v_flex()
            .gap_6()
            .children(vec![
                example_group_with_title(
                    "Basic Usage",
                    vec![
                        single_example(
                            "Empty TabBar",
                            TabBar::new("empty_tab_bar").into_any_element(),
                        ),
                        single_example(
                            "With Tabs",
                            TabBar::new("tab_bar_with_tabs")
                                .child(Tab::new("tab1"))
                                .child(Tab::new("tab2"))
                                .child(Tab::new("tab3"))
                                .into_any_element(),
                        ),
                    ],
                ),
                example_group_with_title(
                    "With Start and End Children",
                    vec![single_example(
                        "Full TabBar",
                        TabBar::new("full_tab_bar")
                            .start_child(Button::new("start_button", "Start"))
                            .child(Tab::new("tab1"))
                            .child(Tab::new("tab2"))
                            .child(Tab::new("tab3"))
                            .end_child(Button::new("end_button", "End"))
                            .into_any_element(),
                    )],
                ),
            ])
            .into_any_element()
    }
}

#[cfg(all(test, debug_assertions))]
mod tests {
    use super::*;
    use gpui::{Modifiers, TestAppContext, point, size};
    use serde::Deserialize;

    struct ToolbarFixture {
        clicks: usize,
        disabled: bool,
    }

    impl Render for ToolbarFixture {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            v_flex().size_full().child(
                tool_window_header("Inspection tools", cx)
                    .child(
                        IconButton::toolbar("check", IconName::ListTodo, "Inspect")
                            .disabled(self.disabled)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.clicks += 1;
                                this.disabled = true;
                                cx.notify();
                            })),
                    )
                    .child(
                        IconButton::toolbar("next", IconName::ChevronDown, "Next")
                            .disabled(true)
                            .aria_description("No more results"),
                    ),
            )
        }
    }

    #[gpui::test]
    fn toolbar_density_hitbox_and_accessibility(cx: &mut TestAppContext) {
        #[derive(Deserialize)]
        struct Tree {
            nodes: std::collections::HashMap<String, Node>,
        }
        #[derive(Deserialize)]
        struct Node {
            aria: Attributes,
        }
        #[derive(Deserialize)]
        struct Attributes {
            role: String,
            label: Option<String>,
            description: Option<String>,
        }
        cx.update(|cx| {
            let settings = settings::SettingsStore::test(cx);
            cx.set_global(settings);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
        });
        let (view, cx) = cx.add_window_view(|_, _| ToolbarFixture {
            clicks: 0,
            disabled: false,
        });
        cx.simulate_accessibility_activation();
        cx.run_until_parked();
        let bounds = cx.debug_bounds("ICON-ListTodo").expect("inspect control");
        let extent = cx.update(|window, cx| DynamicSpacing::Base24.rems(cx) * window.rem_size());
        assert_eq!(bounds.size, size(extent, extent));
        for position in [bounds.origin + point(px(2.), px(2.)), bounds.center()] {
            cx.simulate_click(position, Modifiers::none());
            cx.run_until_parked();
            assert_eq!(view.read_with(&*cx, |view, _| view.clicks), 1);
            assert_eq!(cx.debug_bounds("ICON-ListTodo"), Some(bounds));
        }
        cx.update(|window, _| {
            let json = window.debug_a11y_tree_json().expect("accessibility tree");
            let tree: Tree = settings::parse_json_with_comments(&json).expect("toolbar tree");
            for (role, label, description) in [
                ("Toolbar", "Inspection tools", None),
                ("Button", "Inspect", Some(crate::t("Unavailable"))),
                ("Button", "Next", Some("No more results")),
            ] {
                let node = tree
                    .nodes
                    .values()
                    .find(|node| {
                        node.aria.role == role && node.aria.label.as_deref() == Some(label)
                    })
                    .expect(label);
                assert_eq!(node.aria.description.as_deref(), description);
            }
        });
    }
}
