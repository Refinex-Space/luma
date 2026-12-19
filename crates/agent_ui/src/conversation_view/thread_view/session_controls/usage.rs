use super::*;
use ui::utils::format_number_with_commas;

fn tokens(count: u64) -> String {
    format_number_with_commas(count.into())
}

fn segment_counts(usage: &acp_thread::TokenUsage) -> Option<(u64, u64, u64)> {
    let total = usage.max_tokens.filter(|total| *total > 0)?;
    let used = usage.used_tokens?;
    if usage.input_tokens.checked_add(usage.output_tokens) == Some(used) {
        Some((usage.input_tokens, usage.output_tokens, total))
    } else {
        // Some ACP providers report a context total and unrelated billing counters.
        Some((used, 0, total))
    }
}

fn context_map(usage: &acp_thread::TokenUsage, cx: &App) -> impl IntoElement {
    let values = segment_counts(usage);
    let accent = cx.theme().colors().icon_accent;
    let secondary = cx.theme().status().success;
    let empty = cx.theme().colors().border_variant;
    let cells = gpui::canvas(
        |_, _, _| (),
        move |bounds, _, window, _| {
            let gap = px(2.);
            let width = (bounds.size.width - gap * 19.) / 20.;
            let height = (bounds.size.height - gap * 4.) / 5.;
            if width <= px(0.) || height <= px(0.) {
                return;
            }
            let (input, used) = values.map_or((0., 0.), |(input, output, total)| {
                (
                    input as f64 / total as f64 * 100.,
                    input.saturating_add(output) as f64 / total as f64 * 100.,
                )
            });
            for index in 0..100 {
                let origin = bounds.origin
                    + gpui::point(
                        (width + gap) * (index % 20) as f32,
                        (height + gap) * (index / 20) as f32,
                    );
                let left = index as f64;
                for (end, color) in [(100., empty), (used, secondary), (input, accent)] {
                    let fraction = (end - left).clamp(0., 1.) as f32;
                    if fraction > 0. {
                        window.paint_quad(
                            gpui::fill(
                                gpui::Bounds::new(origin, gpui::size(width * fraction, height)),
                                color,
                            )
                            .corner_radii(px(1.5)),
                        );
                    }
                }
            }
        },
    )
    .size_full();
    div()
        .w_full()
        .h_12()
        .flex_none()
        .debug_selector(|| "context-window-map".into())
        .child(cells)
}

impl ThreadView {
    fn request_history(&self, cx: &Context<Self>) -> Option<Div> {
        let native = self.as_native_thread(cx)?;
        let thread = native.read(cx);
        let mut recent = self
            .thread
            .read(cx)
            .entries()
            .iter()
            .enumerate()
            .rev()
            .filter_map(|(index, entry)| {
                let message = entry.user_message()?;
                let usage = thread.request_usage_for_message(message.client_id.as_ref()?)?;
                Some((index, usage.total_tokens()))
            })
            .take(18)
            .collect::<Vec<_>>();
        if recent.len() < 2 {
            return None;
        }
        let peak = recent
            .iter()
            .map(|(_, tokens)| *tokens)
            .max()
            .filter(|peak| *peak > 0)?;
        recent.reverse();
        Some(
            v_flex()
                .flex_none()
                .w_full()
                .px_1p5()
                .gap_1()
                .child(
                    h_flex()
                        .w_full()
                        .justify_between()
                        .child(
                            Label::new(ui::t("Latest requests"))
                                .size(LabelSize::Small)
                                .color(Color::Muted),
                        )
                        .child(
                            Label::new(tokens(peak))
                                .size(LabelSize::Small)
                                .color(Color::Muted),
                        ),
                )
                .child(h_flex().w_full().h_12().gap_1().items_end().children(
                    recent.into_iter().map(|(index, total)| {
                        let label = ui::t("{count} tokens used").replace("{count}", &tokens(total));
                        div()
                            .id(("usage-turn", index))
                            .debug_selector(move || format!("usage-turn-{index}"))
                            .flex_1()
                            .h_full()
                            .max_w_8()
                            .flex()
                            .items_end()
                            .cursor_pointer()
                            .tab_index(0isize)
                            .tab_stop(true)
                            .role(gpui::Role::Button)
                            .aria_label(label.clone())
                            .tooltip(Tooltip::text(label))
                            .group("usage-bar")
                            .child(
                                div()
                                    .rounded_sm()
                                    .w_full()
                                    .min_h(px(2.))
                                    .h(relative(total as f32 / peak as f32))
                                    .bg(cx.theme().colors().icon_accent.opacity(0.65))
                                    .group_hover("usage-bar", |bar| {
                                        bar.bg(cx.theme().colors().icon_accent)
                                    }),
                            )
                            .on_click(
                                cx.listener(move |this, _, _, cx| this.scroll_to_entry(index, cx)),
                            )
                    }),
                )),
        )
    }

    fn render_context_usage(
        &self,
        usage: acp_thread::TokenUsage,
        details: &SessionDetails,
        cx: &Context<Self>,
    ) -> Div {
        let used = usage.used_tokens;
        let total = usage.max_tokens.filter(|total| *total > 0);
        let fraction = used
            .zip(total)
            .map(|(used, total)| used as f64 / total as f64);
        let warning = fraction.is_some_and(|ratio| ratio >= 0.85);
        let has_data = usage.input_tokens > 0 || usage.output_tokens > 0;
        let remaining = used
            .zip(total)
            .map(|(used, limit)| limit.saturating_sub(used));
        let percent = fraction.map(|value| {
            ui::t("{percent}% used").replace("{percent}", &format!("{:.0}", value * 100.))
        });
        let summary = used.map(tokens).unwrap_or_else(|| "—".into());
        v_flex()
            .w_full()
            .flex_none()
            .gap_2()
            .pt_2()
            .child(
                h_flex()
                    .w_full()
                    .px_1p5()
                    .justify_between()
                    .gap_2()
                    .child(Label::new(ui::t("Context window")).weight(gpui::FontWeight::MEDIUM))
                    .when_some(percent, |row, percent| {
                        row.child(
                            Label::new(percent)
                                .size(LabelSize::Small)
                                .color(if warning {
                                    Color::Warning
                                } else {
                                    Color::Accent
                                }),
                        )
                    }),
            )
            .child(
                h_flex()
                    .px_1p5()
                    .gap_1p5()
                    .min_w_0()
                    .child(
                        div()
                            .text_size(rems_from_px(23_f32))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .child(summary),
                    )
                    .when_some(total, |row, total| {
                        row.child(
                            Label::new(format!("/ {}", tokens(total)))
                                .color(Color::Muted)
                                .truncate(),
                        )
                    }),
            )
            .when(total.is_some(), |panel| {
                panel.child(div().px_1p5().child(context_map(&usage, cx)))
            })
            .when_some(remaining, |panel, left| {
                panel.child(Self::session_row(ui::t("Tokens remaining"), tokens(left)))
            })
            .when(used.is_none(), |panel| {
                panel.child(
                    div()
                        .px_1p5()
                        .text_ui_sm(cx)
                        .text_color(cx.theme().colors().text_muted)
                        .child(if self.has_visible_conversation(cx) {
                            ui::t("Not reported")
                        } else {
                            ui::t("Usage appears after the first response.")
                        }),
                )
            })
            .when(has_data, |panel| {
                panel.child(
                    div()
                        .w_full()
                        .debug_selector(|| "usage-breakdown".into())
                        .child(
                            Self::detail_action(
                                "usage-breakdown",
                                IconName::AgentActivity,
                                ui::t("Usage breakdown"),
                                "",
                                if details.show_breakdown {
                                    IconName::ChevronDown
                                } else {
                                    IconName::ChevronRight
                                },
                            )
                            .aria_expanded(details.show_breakdown)
                            .on_click(cx.listener(|this, _, _, cx| {
                                if let Some(details) = &mut this.details {
                                    details.show_breakdown = !details.show_breakdown;
                                    cx.notify();
                                }
                            })),
                        ),
                )
            })
            .when(has_data && details.show_breakdown, |panel| {
                panel.children(
                    [
                        (
                            "usage-input",
                            ui::t("Input tokens"),
                            usage.input_tokens,
                            cx.theme().colors().icon_accent,
                        ),
                        (
                            "usage-output",
                            ui::t("Output tokens"),
                            usage.output_tokens,
                            cx.theme().status().success,
                        ),
                    ]
                    .into_iter()
                    .map(|(id, name, value, color)| {
                        h_flex()
                            .debug_selector(|| id.into())
                            .px_2()
                            .gap_2()
                            .w_full()
                            .child(div().size_2().rounded_sm().bg(color))
                            .child(Label::new(name).size(LabelSize::Small).color(Color::Muted))
                            .child(div().flex_1())
                            .child(Label::new(tokens(value)).size(LabelSize::Small))
                    }),
                )
            })
    }

    fn quota_window(window: &language_model::QuotaWindow, show_used: bool, cx: &App) -> Div {
        let duration = match window.duration_seconds {
            Some(18_000) => ui::t("5 hours").to_owned(),
            Some(604_800) => ui::t("Weekly").to_owned(),
            Some(seconds) if seconds % 86400 == 0 => format!("{}d", seconds / 86400),
            Some(seconds) if seconds % 3600 == 0 => format!("{}h", seconds / 3600),
            Some(seconds) if seconds % 60 == 0 => format!("{}m", seconds / 60),
            Some(seconds) => format!("{seconds}s"),
            None => ui::t("Usage window").to_owned(),
        };
        let name = match &window.name {
            Some(name) => format!("{name} · {duration}"),
            None => duration,
        };
        let remaining = (100. - window.used_percent).clamp(0., 100.);
        let reset = window
            .resets_at
            .and_then(|seconds| chrono::DateTime::from_timestamp(seconds, 0))
            .map(|time| {
                time.with_timezone(&chrono::Local)
                    .format("%m/%d %H:%M")
                    .to_string()
            });
        let value = if show_used {
            window.used_percent.clamp(0., 100.)
        } else {
            remaining
        };
        let label = if value > 0. && value < 1. {
            "<1%".to_owned()
        } else {
            format!("{}%", value.floor())
        };
        v_flex()
            .w_full()
            .gap_1()
            .px_1p5()
            .flex_none()
            .debug_selector({
                let name = name.clone();
                move || format!("quota-window-{name}")
            })
            .child(
                h_flex()
                    .justify_between()
                    .gap_2()
                    .child(Label::new(name).size(LabelSize::Small).truncate())
                    .child(
                        Label::new(label)
                            .size(LabelSize::Small)
                            .color(if remaining <= 10. {
                                Color::Warning
                            } else {
                                Color::Default
                            }),
                    ),
            )
            .child(
                div()
                    .w_full()
                    .h_1p5()
                    .rounded_full()
                    .bg(cx.theme().colors().border_variant)
                    .child(
                        div()
                            .rounded_full()
                            .h_full()
                            .w(relative(value as f32 / 100.))
                            .bg(if remaining <= 10. {
                                cx.theme().status().warning
                            } else {
                                cx.theme().colors().icon_accent
                            }),
                    ),
            )
            .when_some(reset, |panel, time| {
                panel.child(
                    Label::new(format!("{} {time}", ui::t("Resets")))
                        .color(Color::Muted)
                        .size(LabelSize::Small),
                )
            })
    }

    pub(super) fn render_usage(
        &self,
        content: Stateful<Div>,
        details: &SessionDetails,
        cx: &Context<Self>,
    ) -> Stateful<Div> {
        let thread = self.thread.read(cx);
        let native = self.as_native_thread(cx);
        let native = native.as_ref().map(|native| native.read(cx));
        let model = native.and_then(|thread| thread.model());
        let usage = thread.token_usage();
        let cumulative = native
            .map(|thread| thread.cumulative_token_usage().total_tokens())
            .filter(|tokens| *tokens > 0);

        let limit = usage
            .and_then(|usage| usage.max_tokens)
            .filter(|limit| *limit > 0)
            .or_else(|| {
                model
                    .map(|model| model.max_token_count())
                    .filter(|limit| *limit > 0)
            });
        let account = details.account.as_ref();
        let quota = if details.loading.is_some() {
            Some(ui::t("Loading…").to_owned())
        } else if !details.quota.is_empty() {
            Some(details.quota.join("\n"))
        } else if !details.can_refresh {
            Some(ui::t("This provider does not report account limits.").to_owned())
        } else if account.is_some_and(|account| account.exhausted) {
            Some(ui::t("Quota exceeded").to_owned())
        } else if account.is_none_or(|account| {
            account.windows.is_empty() && account.credits.is_none() && !account.unlimited_credits
        }) {
            Some(ui::t("Not reported").to_owned())
        } else {
            None
        };
        let mut usage = usage.cloned().unwrap_or_default();
        usage.max_tokens = limit;
        let latest_compaction =
            thread
                .entries()
                .iter()
                .enumerate()
                .rev()
                .find_map(|(index, entry)| {
                    if let AgentThreadEntry::ContextCompaction(compaction) = entry {
                        Some((index, compaction))
                    } else {
                        None
                    }
                });
        content
            .when_some(model, |panel, model| {
                panel.child(
                    h_flex()
                        .px_1p5()
                        .py_1()
                        .gap_2()
                        .min_w_0()
                        .child(
                            match LanguageModelRegistry::read_global(cx)
                                .provider(&model.provider_id())
                                .map(|provider| provider.icon())
                            {
                                Some(language_model::IconOrSvg::Icon(name)) => Icon::new(name),
                                Some(language_model::IconOrSvg::Svg(svg)) => {
                                    Icon::from_external_svg(svg)
                                }
                                None => Icon::new(IconName::AgentUsage),
                            }
                            .color(Color::Muted)
                            .size(IconSize::Medium),
                        )
                        .child(
                            Label::new(model.name.0.clone())
                                .size(LabelSize::Small)
                                .weight(gpui::FontWeight::MEDIUM)
                                .truncate(),
                        )
                        .child(div().flex_1())
                        .child(
                            Label::new(model.provider_name.0.clone())
                                .size(LabelSize::Small)
                                .color(Color::Muted)
                                .truncate(),
                        ),
                )
            })
            .child(self.render_context_usage(usage, details, cx))
            .when_some(latest_compaction, |panel, (index, compaction)| {
                let label = match compaction.status {
                    acp_thread::ContextCompactionStatus::Completed => ui::t("Context Compacted"),
                    acp_thread::ContextCompactionStatus::Failed => ui::t("Compaction Failed"),
                    acp_thread::ContextCompactionStatus::Canceled => ui::t("Compaction Canceled"),
                    acp_thread::ContextCompactionStatus::InProgress => ui::t("Compacting Context…"),
                    _ => ui::t("Context Compaction"),
                };
                panel.child(
                    Self::detail_action(
                        "recent-compaction",
                        IconName::Compact,
                        label,
                        "",
                        IconName::ChevronRight,
                    )
                    .on_click(cx.listener(move |this, _, window, cx| {
                        if !this.entry_view_state.read(cx).is_compaction_expanded(index) {
                            this.toggle_compaction_expansion(index, window, cx);
                        }
                        this.scroll_to_entry(index, cx);
                    })),
                )
            })
            .when_some(cumulative, |panel, total| {
                panel.child(Self::session_row(ui::t("Session tokens"), tokens(total)))
            })
            .when_some(thread.cost(), |panel, cost| {
                panel.child(Self::session_row(
                    ui::t("Cost"),
                    format!("{:.4} {}", cost.amount, cost.currency),
                ))
            })
            .children(self.request_history(cx))
            .child(
                v_flex()
                    .flex_none()
                    .w_full()
                    .mt_3()
                    .pt_3()
                    .gap_2p5()
                    .border_t_1()
                    .border_color(cx.theme().colors().border_variant)
                    .child(
                        h_flex()
                            .w_full()
                            .justify_between()
                            .px_1p5()
                            .gap_2()
                            .child(
                                Label::new(ui::t("Account quota"))
                                    .weight(gpui::FontWeight::MEDIUM)
                                    .truncate(),
                            )
                            .when_some(
                                account.and_then(|account| account.plan.as_ref()),
                                |row, plan| {
                                    row.child(
                                        div()
                                            .min_w_0()
                                            .px_1p5()
                                            .py_0p5()
                                            .rounded_md()
                                            .bg(cx.theme().colors().element_background)
                                            .child(
                                                Label::new(plan.replace('_', " ").to_uppercase())
                                                    .size(LabelSize::Small)
                                                    .truncate(),
                                            ),
                                    )
                                },
                            ),
                    )
                    .when_some(account, |panel, account| {
                        panel
                            .when(!account.windows.is_empty(), |card| {
                                card.child(
                                    h_flex()
                                        .mx_1p5()
                                        .gap_0p5()
                                        .rounded_md()
                                        .p_0p5()
                                        .bg(cx.theme().colors().element_background.opacity(0.6))
                                        .children(
                                            [(false, ui::t("Remaining")), (true, ui::t("Used"))]
                                                .into_iter()
                                                .map(|(show_used, label)| {
                                                    let active = details.show_used == show_used;
                                                    div()
                                                        .flex_1()
                                                        .min_w_0()
                                                        .debug_selector(move || {
                                                            format!("quota-mode-{show_used}")
                                                        })
                                                        .child(
                                                            ButtonLike::new((
                                                                "quota-mode",
                                                                show_used as usize,
                                                            ))
                                                            .size(ButtonSize::Medium)
                                                            .full_width()
                                                            .tab_index(0isize)
                                                            .toggle_state(active)
                                                            .aria_label(label)
                                                            .selected_style(ButtonStyle::Filled)
                                                            .child(
                                                                Label::new(label)
                                                                    .size(LabelSize::Small)
                                                                    .color(if active {
                                                                        Color::Default
                                                                    } else {
                                                                        Color::Muted
                                                                    }),
                                                            )
                                                            .on_click(cx.listener(
                                                                move |this, _, _, cx| {
                                                                    if let Some(details) =
                                                                        &mut this.details
                                                                    {
                                                                        details.show_used =
                                                                            show_used;
                                                                        cx.notify();
                                                                    }
                                                                },
                                                            )),
                                                        )
                                                }),
                                        ),
                                )
                            })
                            .children(
                                account.windows.iter().map(|window| {
                                    Self::quota_window(window, details.show_used, cx)
                                }),
                            )
                            .when_some(
                                if account.unlimited_credits {
                                    Some(ui::t("Unlimited").to_owned())
                                } else {
                                    account.credits.map(|value| value.to_string())
                                },
                                |card, value| {
                                    card.child(Self::session_row(ui::t("Credits"), value))
                                },
                            )
                    })
                    .when_some(quota, |card, quota| {
                        card.child(
                            div()
                                .px_1p5()
                                .text_ui_sm(cx)
                                .text_color(if account.is_some_and(|account| account.exhausted) {
                                    cx.theme().status().warning
                                } else {
                                    cx.theme().colors().text_muted
                                })
                                .child(quota),
                        )
                    }),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn context_segments_keep_unreported_and_inconsistent_totals_distinct() {
        let mut usage = acp_thread::TokenUsage {
            max_tokens: Some(100),
            ..Default::default()
        };
        assert_eq!(segment_counts(&usage), None);
        usage.used_tokens = Some(25);
        usage.input_tokens = 13;
        assert_eq!(segment_counts(&usage), Some((25, 0, 100)));
        usage.output_tokens = 12;
        assert_eq!(segment_counts(&usage), Some((13, 12, 100)));
        usage.max_tokens = Some(0);
        assert_eq!(segment_counts(&usage), None);
    }
}
