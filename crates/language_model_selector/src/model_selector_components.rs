use gpui::{Action, ClickEvent, FocusHandle, FontWeight, Role, prelude::*};
use language_model::DisabledReason;
use ui::{ButtonLike, Chip, HighlightedLabel, KeyBinding, LabelLike, Tooltip, prelude::*};
use zed_actions::agent::{CycleFavoriteModels, ToggleModelSelector};

pub fn selector_trigger(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    icon: Icon,
    expanded: bool,
    max_width: Pixels,
    cx: &App,
) -> ButtonLike {
    let label = label.into();
    let id = id.into();
    let colors = cx.theme().colors();
    let (chevron, foreground) = if expanded {
        (
            IconName::ChevronUp,
            Color::Custom(ui::utils::ensure_minimum_contrast(
                Color::Accent.color(cx),
                colors.panel_background,
                65.,
            )),
        )
    } else {
        let foreground = if ui::utils::calculate_contrast_ratio(
            colors.text_muted,
            colors.panel_background,
        ) < 4.5
        {
            Color::Default
        } else {
            Color::Muted
        };
        (IconName::ChevronDown, foreground)
    };
    ButtonLike::new(id.clone())
        .size(ButtonSize::None)
        .height(px(28.).into())
        .style(ButtonStyle::Transparent)
        .aria_label(label.clone())
        .aria_expanded(expanded)
        .child(
            h_flex()
                .debug_selector(|| format!("selector-trigger-{id}"))
                .h_full()
                .max_w(max_width)
                .min_w_0()
                .rounded(px(7.))
                .px(px(6.))
                .gap_1()
                .when(expanded, |this| this.bg(colors.ghost_element_selected))
                .group_hover("", |style| style.bg(colors.ghost_element_hover))
                .child(icon.size(IconSize::Medium))
                .child(
                    Label::new(label)
                        .size(LabelSize::Small)
                        .weight(FontWeight::MEDIUM)
                        .color(foreground)
                        .truncate(),
                )
                .child(Icon::new(chevron).size(IconSize::XSmall).color(foreground)),
        )
}

enum ModelIcon {
    Name(IconName),
    Path(SharedString),
}

#[derive(IntoElement)]
pub struct ModelSelectorHeader {
    title: SharedString,
    has_border: bool,
}

impl ModelSelectorHeader {
    pub fn new(title: impl Into<SharedString>, has_border: bool) -> Self {
        Self {
            title: title.into(),
            has_border,
        }
    }
}

impl RenderOnce for ModelSelectorHeader {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        h_flex()
            .w_full()
            .min_w_0()
            .px_3()
            .py_1()
            .when(self.has_border, |this| {
                this.mt_1()
                    .pt_2()
                    .border_t_1()
                    .border_color(cx.theme().colors().border_variant.opacity(0.7))
            })
            .child(
                Label::new(self.title)
                    .size(LabelSize::XSmall)
                    .weight(FontWeight::MEDIUM)
                    .color(Color::Muted)
                    .truncate(),
            )
    }
}

#[derive(IntoElement)]
pub struct ModelSelectorListItem {
    index: usize,
    title: SharedString,
    highlights: Vec<usize>,
    description: Option<AnyElement>,
    icon: Option<ModelIcon>,
    is_selected: bool,
    is_focused: bool,
    is_latest: bool,
    is_favorite: bool,
    disabled: Option<DisabledReason>,
    warning: Option<SharedString>,
    on_toggle_favorite: Option<Box<dyn Fn(&ClickEvent, &mut Window, &mut App) + 'static>>,
    cost_info: Option<SharedString>,
}

impl ModelSelectorListItem {
    pub fn new(index: usize, title: impl Into<SharedString>) -> Self {
        Self {
            index,
            title: title.into(),
            highlights: Vec::new(),
            description: None,
            icon: None,
            is_selected: false,
            is_focused: false,
            is_latest: false,
            is_favorite: false,
            disabled: None,
            warning: None,
            on_toggle_favorite: None,
            cost_info: None,
        }
    }

    pub fn highlights(mut self, positions: Vec<usize>) -> Self {
        self.highlights = positions;
        self
    }

    pub fn description(mut self, description: impl IntoElement) -> Self {
        self.description = Some(description.into_any_element());
        self
    }

    pub fn warning(mut self, warning: impl Into<SharedString>) -> Self {
        self.warning = Some(warning.into());
        self
    }

    pub fn icon(mut self, icon: IconName) -> Self {
        self.icon = Some(ModelIcon::Name(icon));
        self
    }

    pub fn icon_path(mut self, path: SharedString) -> Self {
        self.icon = Some(ModelIcon::Path(path));
        self
    }

    pub fn is_selected(mut self, is_selected: bool) -> Self {
        self.is_selected = is_selected;
        self
    }

    pub fn disabled(mut self, disabled: Option<DisabledReason>) -> Self {
        self.disabled = disabled;
        self
    }

    pub fn is_focused(mut self, is_focused: bool) -> Self {
        self.is_focused = is_focused;
        self
    }

    pub fn is_latest(mut self, is_latest: bool) -> Self {
        self.is_latest = is_latest;
        self
    }

    pub fn is_favorite(mut self, is_favorite: bool) -> Self {
        self.is_favorite = is_favorite;
        self
    }

    pub fn on_toggle_favorite(
        mut self,
        handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_toggle_favorite = Some(Box::new(handler));
        self
    }

    pub fn cost_info(mut self, cost_info: Option<SharedString>) -> Self {
        self.cost_info = cost_info;
        self
    }
}

impl RenderOnce for ModelSelectorListItem {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let colors = cx.theme().colors();
        let is_disabled = self.disabled.is_some();
        let icon_color = if is_disabled {
            Color::Disabled
        } else if self.is_selected || self.is_focused {
            Color::Accent
        } else {
            Color::Muted
        };

        let icon = match self.icon {
            Some(ModelIcon::Name(name)) => Icon::new(name),
            Some(ModelIcon::Path(path)) => Icon::from_external_svg(path),
            None => Icon::new(IconName::AgentModel),
        };

        let description = match &self.disabled {
            Some(reason) => Some(reason.0.clone().into_any_element()),
            None => self.description,
        };
        let index = self.index;
        let title = h_flex()
            .w_full()
            .min_w_0()
            .gap_1()
            .child(
                HighlightedLabel::new(self.title.clone(), self.highlights)
                    .weight(FontWeight::MEDIUM)
                    .when(is_disabled, |this| this.color(Color::Disabled))
                    .truncate(),
            )
            .when(self.is_selected, |this| {
                this.child(
                    div()
                        .flex_none()
                        .debug_selector(|| format!("selector-current-{index}"))
                        .child(Icon::new(IconName::Check).color(Color::Accent)),
                )
            })
            .when(self.is_latest, |this| {
                this.child(
                    Chip::new(ui::t("Latest"))
                        .label_color(Color::Muted)
                        .border_color(colors.border_variant),
                )
            });

        let text = v_flex()
            .flex_1()
            .min_w_0()
            .overflow_hidden()
            .child(title)
            .when_some(description, |this, description| {
                this.child(
                    div()
                        .w_full()
                        .min_w_0()
                        .max_h(rems(1.35))
                        .overflow_hidden()
                        .child(
                            LabelLike::new()
                                .size(LabelSize::Small)
                                .color(if is_disabled {
                                    Color::Warning
                                } else {
                                    Color::Muted
                                })
                                .truncate()
                                .child(description),
                        ),
                )
            });

        div().px_1().py(px(1.)).child(
            h_flex()
                .id(index)
                .debug_selector(|| format!("selector-row-{index}"))
                .role(Role::ListBoxOption)
                .aria_label(self.title.clone())
                .aria_selected(self.is_selected)
                .group("selector-row")
                .w_full()
                .min_w_0()
                .min_h(px(36.))
                .rounded(px(7.))
                .px_2()
                .py_1()
                .gap_2()
                .when(self.is_selected && !self.is_focused, |row| {
                    row.bg(colors.ghost_element_selected.opacity(0.65))
                })
                .when(self.is_focused, |this| {
                    this.aria_active_descendant()
                        .bg(colors.ghost_element_selected)
                })
                .when_some(self.disabled, |this, reason| {
                    this.cursor_not_allowed()
                        .aria_description(reason.0.clone())
                        .tooltip(Tooltip::text(reason.0))
                })
                .when(!is_disabled, |this| {
                    this.hover(|style| style.bg(colors.ghost_element_hover))
                        .active(|style| style.bg(colors.ghost_element_active))
                })
                .child(
                    h_flex()
                        .flex_none()
                        .justify_center()
                        .size(px(24.))
                        .rounded(px(6.))
                        .bg(colors.elevated_surface_background)
                        .border_1()
                        .border_color(colors.border_variant)
                        .child(icon.size(IconSize::Medium).color(icon_color)),
                )
                .child(text)
                .when_some(self.cost_info, |this, cost| {
                    let caption = if cost.ends_with('×') {
                        ui::t("Cost multiplier")
                    } else if cost.contains('$') {
                        ui::t("Cost per million tokens")
                    } else {
                        ui::t("Cost")
                    };

                    this.child(
                        h_flex().max_w(rems(6.)).child(
                            Chip::new(cost.clone())
                                .truncate()
                                .label_color(Color::Muted)
                                .border_color(colors.border_variant)
                                .tooltip(Tooltip::text(format!("{caption} · {cost}"))),
                        ),
                    )
                })
                .when_some(self.warning, |this, warning| {
                    this.aria_description(warning)
                        .child(Icon::new(IconName::Warning).color(Color::Warning))
                })
                .when(is_disabled, |this| {
                    this.child(
                        Icon::new(if self.is_favorite {
                            IconName::StarFilled
                        } else {
                            IconName::Info
                        })
                        .color(Color::Muted),
                    )
                })
                .when_some(
                    self.on_toggle_favorite.filter(|_| !is_disabled),
                    |this, handler| {
                        let (icon, color, tooltip) = if self.is_favorite {
                            (IconName::StarFilled, Color::Accent, ui::t("Unfavorite"))
                        } else {
                            (IconName::Star, Color::Muted, ui::t("Favorite"))
                        };

                        this.child(
                            IconButton::new(("toggle-favorite", index), icon)
                                .icon_color(color)
                                .icon_size(IconSize::Medium)
                                .aria_label(format!("{tooltip} · {}", self.title))
                                .when(!self.is_favorite && !self.is_focused, |button| {
                                    button.visible_on_hover("selector-row")
                                })
                                .tooltip(Tooltip::text(tooltip))
                                .on_click(handler),
                        )
                    },
                ),
        )
    }
}

#[derive(IntoElement)]
pub struct ModelSelectorFooter {
    action: Box<dyn Action>,
    focus_handle: FocusHandle,
    detail: Option<SharedString>,
}

impl ModelSelectorFooter {
    pub fn new(action: Box<dyn Action>, focus_handle: FocusHandle) -> Self {
        Self {
            action,
            focus_handle,
            detail: None,
        }
    }

    pub fn detail(mut self, detail: impl Into<SharedString>) -> Self {
        self.detail = Some(detail.into());
        self
    }
}

impl RenderOnce for ModelSelectorFooter {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let action = self.action;
        let focus_handle = self.focus_handle;
        let has_detail = self.detail.is_some();

        h_flex()
            .w_full()
            .min_w_0()
            .gap_2()
            .p_1()
            .border_t_1()
            .border_color(cx.theme().colors().border_variant)
            .when_some(self.detail, |this, detail| {
                this.child(
                    div()
                        .id("candidate")
                        .debug_selector(|| "selector-detail".into())
                        .flex_1()
                        .min_w_0()
                        .pl_2()
                        .tooltip(Tooltip::text(detail.clone()))
                        .child(
                            Label::new(detail)
                                .size(LabelSize::Small)
                                .color(Color::Muted)
                                .truncate(),
                        ),
                )
            })
            .child(
                Button::new("configure", ui::t("Configure"))
                    .when(!has_detail, |this| this.full_width())
                    .size(ButtonSize::Medium)
                    .label_size(LabelSize::Small)
                    .start_icon(Icon::new(IconName::Settings).color(Color::Muted))
                    .key_binding(
                        KeyBinding::for_action_in(action.as_ref(), &focus_handle, cx)
                            .size(rems_from_px(12_f32)),
                    )
                    .on_click(move |_, window, cx| {
                        window.dispatch_action(action.boxed_clone(), cx);
                    }),
            )
    }
}

#[derive(IntoElement)]
pub struct ModelSelectorTooltip {
    show_cycle_row: bool,
    current_model: Option<SharedString>,
}

impl ModelSelectorTooltip {
    pub fn new() -> Self {
        Self {
            show_cycle_row: true,
            current_model: None,
        }
    }

    pub fn current_model(mut self, model: impl Into<SharedString>) -> Self {
        self.current_model = Some(model.into());
        self
    }

    pub fn show_cycle_row(mut self, show: bool) -> Self {
        self.show_cycle_row = show;
        self
    }
}

impl RenderOnce for ModelSelectorTooltip {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        v_flex()
            .gap_1()
            .max_w(rems(24.))
            .when_some(self.current_model, |this, model| {
                this.child(Label::new(model).weight(FontWeight::MEDIUM).line_clamp(3))
            })
            .child(
                h_flex()
                    .gap_2()
                    .justify_between()
                    .child(Label::new(ui::t("Change Model")))
                    .child(KeyBinding::for_action(&ToggleModelSelector, cx)),
            )
            .when(self.show_cycle_row, |this| {
                this.child(
                    h_flex()
                        .pt_1()
                        .gap_2()
                        .border_t_1()
                        .border_color(cx.theme().colors().border_variant)
                        .justify_between()
                        .child(Label::new(ui::t("Cycle Favorite Models")))
                        .child(KeyBinding::for_action(&CycleFavoriteModels, cx)),
                )
            })
    }
}
