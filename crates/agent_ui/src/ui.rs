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
use editor::{Editor, EditorElement, EditorStyle};
use gpui::{App, ElementId, Entity, SharedString, TextStyle};
use settings::Settings as _;
use theme_settings::ThemeSettings;
use ui::{IconButton, Tooltip, prelude::*};

pub(crate) fn placeholder_color(background: gpui::Hsla, cx: &App) -> gpui::Hsla {
    ui::utils::ensure_minimum_contrast(cx.theme().colors().text_placeholder, background, 60.)
}

pub(crate) fn render_query_input(
    editor: &Entity<Editor>,
    has_error: bool,
    background: gpui::Hsla,
    cx: &App,
) -> impl IntoElement {
    let theme = cx.theme().colors();
    let (color, use_syntax) = if has_error {
        (Color::Error.color(cx), false)
    } else {
        (theme.text, true)
    };

    let settings = ThemeSettings::get_global(cx);

    let text_style = TextStyle {
        color,
        font_family: settings.ui_font.family.clone(),
        font_features: settings.ui_font.features.clone(),
        font_fallbacks: settings.ui_font.fallbacks.clone(),
        font_size: rems(0.875).into(),
        font_weight: settings.ui_font.weight,
        line_height: relative(1.3),
        ..TextStyle::default()
    };
    let mut style = EditorStyle {
        background,
        local_player: cx.theme().players().local(),
        text: text_style,
        ..EditorStyle::default()
    };
    if use_syntax {
        style.syntax = cx.theme().syntax().clone();
    }
    EditorElement::new(editor, style).with_placeholder_color(placeholder_color(background, cx))
}

pub(crate) fn control_label(background: gpui::Hsla, cx: &App) -> Color {
    let muted = cx.theme().colors().text_muted;
    if ui::utils::calculate_contrast_ratio(muted, background) >= 4.5 {
        Color::Muted
    } else {
        Color::Default
    }
}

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
