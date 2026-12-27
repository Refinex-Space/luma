mod mention_crease;
mod session_notice;
mod terminal_tool_header;
mod undo_reject_toast;

pub use language_model_selector::{
    ModelSelectorFooter, ModelSelectorHeader, ModelSelectorListItem, ModelSelectorTooltip,
};
pub use mention_crease::*;
pub use session_notice::*;
pub use terminal_tool_header::*;
pub use undo_reject_toast::*;

use acp_thread::AgentDescriptionFormat;
use gpui::{App, ElementId, SharedString};
use ui::{IconButton, Tooltip, prelude::*};

pub(crate) fn tool_status_color(color: Color, cx: &App) -> Color {
    Color::Custom(ui::utils::ensure_minimum_contrast(
        color.color(cx),
        cx.theme().colors().panel_background,
        75.0,
    ))
}

pub(crate) fn description(
    text: impl Into<SharedString>,
    format: AgentDescriptionFormat,
) -> AnyElement {
    match format {
        AgentDescriptionFormat::PlainText => text.into().into_any_element(),
        AgentDescriptionFormat::Markdown => markdown::MarkdownLabel(text.into()).into_any_element(),
    }
}

pub(crate) fn description_tooltip(
    text: SharedString,
    format: AgentDescriptionFormat,
) -> impl Fn(&mut Window, &mut App) -> gpui::AnyView {
    Tooltip::element(move |_, _| description(text.clone(), format))
}

pub(crate) fn fast_mode_button(id: impl Into<ElementId>, enabled: bool, cx: &App) -> IconButton {
    let (icon, color) = if enabled {
        (IconName::FastForward, Color::Accent)
    } else {
        (
            IconName::FastForwardOff,
            Color::Custom(cx.theme().colors().icon_disabled.opacity(0.8)),
        )
    };
    IconButton::new(id, icon)
        .icon_size(IconSize::Medium)
        .width(rems_from_px(28_f32))
        .size(ButtonSize::Medium)
        .tab_index(0isize)
        .icon_color(color)
}

/// Returns the appropriate [`DocumentationSide`] for documentation asides
/// in the agent panel, based on the current dock position.
pub fn documentation_aside_side(cx: &gpui::App) -> ui::DocumentationSide {
    use agent_settings::AgentSettings;
    use settings::Settings;
    use ui::DocumentationSide;

    match AgentSettings::get_global(cx).dock {
        settings::DockPosition::Left => DocumentationSide::Right,
        settings::DockPosition::Bottom | settings::DockPosition::Right => DocumentationSide::Left,
    }
}
