use gpui::FontWeight;

use crate::prelude::*;

/// A small, pill-shaped badge that displays a numeric count.
///
/// The count is capped at 99 and displayed as "99+" beyond that.
#[derive(IntoElement, RegisterComponent)]
pub struct CountBadge {
    count: usize,
    tint: Color,
}

impl CountBadge {
    pub fn new(count: usize) -> Self {
        Self {
            count,
            tint: Color::Muted,
        }
    }

    pub fn tint(mut self, tint: Color) -> Self {
        self.tint = tint;
        self
    }
}

impl RenderOnce for CountBadge {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let label = if self.count > 99 {
            "99+".to_string()
        } else {
            self.count.to_string()
        };

        let colors = cx.theme().colors();
        let bg = colors
            .editor_background
            .blend(self.tint.color(cx).opacity(0.2));

        h_flex()
            .absolute()
            .top_neg_0p5()
            .right_neg_0p5()
            .px_0p5()
            .h_3()
            .min_w_3()
            .rounded_full()
            .justify_center()
            .text_center()
            .border_1()
            .border_color(colors.panel_background)
            .bg(bg)
            .child(
                Label::new(label)
                    .size(LabelSize::Custom(rems_from_px(9_f32)))
                    .weight(FontWeight::SEMIBOLD),
            )
    }
}

impl Component for CountBadge {
    fn scope() -> ComponentScope {
        ComponentScope::Status
    }

    fn description() -> &'static str {
        "A small, pill-shaped badge that displays a numeric count."
    }

    fn preview(_window: &mut Window, cx: &mut App) -> AnyElement {
        let container = || {
            div()
                .relative()
                .size_8()
                .border_1()
                .border_color(cx.theme().colors().border)
                .bg(cx.theme().colors().background)
        };

        v_flex()
            .gap_6()
            .child(example_group_with_title(
                "Count Badge",
                vec![
                    single_example(
                        "Basic Count",
                        container().child(CountBadge::new(3)).into_any_element(),
                    ),
                    single_example(
                        "Capped Count",
                        container().child(CountBadge::new(150)).into_any_element(),
                    ),
                ],
            ))
            .into_any_element()
    }
}
