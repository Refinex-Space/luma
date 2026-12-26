use super::*;
use agent_servers::{
    ClaudeAccounting, ClaudeUsage, NativeCatalog, OpenCodeInfo, OpenCodeUsage, QuotaSnapshot,
};
use ui::utils::format_number_with_commas;

pub(super) fn local_time(seconds: i64) -> String {
    chrono::DateTime::from_timestamp(seconds, 0)
        .map(|time| {
            time.with_timezone(&chrono::Local)
                .format("%Y-%m-%d %H:%M")
                .to_string()
        })
        .unwrap_or_else(|| ui::t("Not reported").to_owned())
}

enum QuotaDisplay {
    Selected(bool),
    UsedWithLabel,
}

fn reset_time(seconds: i64, now: i64) -> String {
    let until = seconds.saturating_sub(now);
    let relative = if until <= 0 {
        ui::t("Expired · refresh to check").to_owned()
    } else if until < 3600 {
        ui::t("in {minutes} min").replace("{minutes}", &((until + 59) / 60).to_string())
    } else if until < 86400 {
        // The absolute timestamp is precise. Rounding down switches a
        // two-hour label to one hour on the very next redraw.
        ui::t("in {hours} h").replace("{hours}", &((until + 1800) / 3600).to_string())
    } else {
        return local_time(seconds);
    };
    format!("{} · {relative}", local_time(seconds))
}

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
            let segments = 40;
            let width = (bounds.size.width - gap * (segments - 1) as f32) / segments as f32;
            let height = bounds.size.height;
            if width <= px(0.) || height <= px(0.) {
                return;
            }
            let (input, used) = values.map_or((0., 0.), |(input, output, total)| {
                (
                    input as f64 / total as f64 * segments as f64,
                    input.saturating_add(output) as f64 / total as f64 * segments as f64,
                )
            });
            for index in 0..segments {
                let origin = bounds.origin + gpui::point((width + gap) * index as f32, px(0.));
                let left = index as f64;
                for (end, color) in [(segments as f64, empty), (used, secondary), (input, accent)] {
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
        .h_4()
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

    fn quota_window(
        index: usize,
        window: &language_model::QuotaWindow,
        display: QuotaDisplay,
        cx: &App,
    ) -> Stateful<Div> {
        let show_used = matches!(
            display,
            QuotaDisplay::Selected(true) | QuotaDisplay::UsedWithLabel
        );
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
            Some(name) if window.duration_seconds.is_none() => name.clone(),
            Some(name) => format!("{name} · {duration}"),
            None => duration,
        };
        let remaining = (100. - window.used_percent).clamp(0., 100.);
        let reset = window
            .resets_at
            .map(|seconds| reset_time(seconds, chrono::Utc::now().timestamp()));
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
        let mode = if show_used {
            ui::t("Used")
        } else {
            ui::t("Remaining")
        };
        v_flex()
            .id(("quota-window", index))
            .role(gpui::Role::Label)
            .aria_label(format!("{name} · {mode} {label}"))
            .when_some(reset.as_ref(), |row, time| {
                row.aria_description(format!("{} {time}", ui::t("Resets")))
            })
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
                        Label::new(if matches!(display, QuotaDisplay::UsedWithLabel) {
                            format!("{mode} {label}")
                        } else {
                            label
                        })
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

    fn native_limits(snapshot: &QuotaSnapshot, show_used: bool, cx: &App) -> Div {
        let row = |id: &'static str, heading: &'static str, value: String| {
            let label = format!("{heading} · {value}");
            Self::session_row(heading, value)
                .id(id)
                .role(gpui::Role::Label)
                .aria_label(label)
        };
        v_flex()
            .w_full()
            .flex_none()
            .gap_2()
            .when_some(snapshot.ordinary_usage_allowed, |panel, allowed| {
                let value = if allowed {
                    ui::t("Allowed")
                } else {
                    ui::t("Blocked")
                };
                panel.child(row(
                    "quota-status",
                    ui::t("Included usage"),
                    value.to_owned(),
                ))
            })
            .when_some(snapshot.reset_credits, |panel, count| {
                panel.child(row("quota-resets", ui::t("Reset credits"), tokens(count)))
            })
            .children(snapshot.buckets.iter().map(|(id, bucket)| {
                let name = match bucket.name.as_deref() {
                    Some(name) if name != id => format!("{name} · {id}"),
                    _ => id.clone(),
                };
                let credits = if bucket.unlimited == Some(true) {
                    Some(ui::t("Unlimited").to_owned())
                } else if let Some(Some(balance)) = &bucket.balance {
                    Some(balance.clone())
                } else {
                    bucket.has_credits.map(|has_credits| {
                        if has_credits {
                            ui::t("Available")
                        } else {
                            ui::t("None")
                        }
                        .to_owned()
                    })
                };
                let label = match &bucket.reason {
                    Some(reason) => Some(reason.replace('_', " ")),
                    None if bucket.spend_control_reached == Some(true) => {
                        Some(ui::t("Spending limit reached").to_owned())
                    }
                    _ => None,
                };
                let id = id.clone();
                v_flex()
                    .id(gpui::ElementId::Name(format!("quota-bucket-{id}").into()))
                    .role(gpui::Role::Group)
                    .aria_label(name.clone())
                    .debug_selector(move || format!("quota-bucket-{id}"))
                    .w_full()
                    .flex_none()
                    .border_t_1()
                    .border_color(cx.theme().colors().border_variant)
                    .pt_2()
                    .gap_1p5()
                    .child(
                        div().px_1p5().child(
                            Label::new(name)
                                .weight(gpui::FontWeight::MEDIUM)
                                .line_clamp(2),
                        ),
                    )
                    .when_some(
                        bucket
                            .plan
                            .as_ref()
                            .filter(|plan| snapshot.plan.as_ref() != Some(*plan)),
                        |card, plan| card.child(row("quota-plan", ui::t("Plan"), plan.clone())),
                    )
                    .when_some(bucket.model.as_ref(), |card, model| {
                        card.child(row("quota-model", ui::t("Model"), model.clone()))
                    })
                    .children(bucket.windows().enumerate().map(|(index, window)| {
                        Self::quota_window(index, &window, QuotaDisplay::Selected(show_used), cx)
                    }))
                    .when_some(credits, |card, value| {
                        card.child(row("quota-credits", ui::t("Credits"), value))
                    })
                    .when_some(bucket.spend.as_ref(), |card, spend| {
                        card.child(row("quota-spending", ui::t("Spending"), spend.clone()))
                    })
                    .when_some(label, |card, label| {
                        card.child(
                            div().px_1p5().child(
                                Label::new(label)
                                    .size(LabelSize::Small)
                                    .color(Color::Warning)
                                    .line_clamp(3),
                            ),
                        )
                    })
            }))
    }

    fn request_usage_refresh(&mut self, cx: &mut Context<Self>) {
        if let Some(catalog) = NativeCatalog::for_thread(&self.thread, cx) {
            let result = catalog.refresh(cx);
            if let Some(details) = &mut self.details {
                details.quota.clear();
                if result.is_err() {
                    details.quota.push(ui::t("Failed to load quota").to_owned());
                }
                cx.notify();
            }
        } else {
            self.refresh_quota(cx);
        }
    }

    fn claude_counts(usage: &ClaudeUsage) -> Div {
        Self::reported_counts([
            (ui::t("Input"), usage.input.map(tokens)),
            (ui::t("Output"), usage.output.map(tokens)),
            (ui::t("Cached input"), usage.cache_read.map(tokens)),
            (ui::t("Cache writes"), usage.cache_write.map(tokens)),
            (
                ui::t("Reported cost"),
                usage.cost_usd.map(|amount| format!("{amount} USD")),
            ),
        ])
    }

    fn reported_counts<const N: usize>(counts: [(&'static str, Option<String>); N]) -> Div {
        let fields = counts
            .into_iter()
            .enumerate()
            .filter_map(|(index, (name, value))| {
                let value = value?;
                let label = format!("{name} · {value}");
                Some(
                    h_flex()
                        .id(("native-count", index))
                        .role(gpui::Role::Label)
                        .aria_label(label.clone())
                        .tooltip(Tooltip::text(label))
                        .gap_1()
                        .min_w_0()
                        .child(Label::new(name).color(Color::Muted).size(LabelSize::Small))
                        .child(Label::new(value).size(LabelSize::Small).truncate()),
                )
            });
        h_flex()
            .w_full()
            .px_1p5()
            .gap_x_3()
            .gap_y_1()
            .flex_wrap()
            .children(fields)
    }

    fn usage_section(id: &'static str, title: &'static str, cx: &App) -> Stateful<Div> {
        v_flex()
            .id(id)
            .debug_selector(move || id.to_owned())
            .role(gpui::Role::Group)
            .aria_label(title)
            .w_full()
            .flex_none()
            .child(Self::section_heading(title, cx))
    }

    fn open_code_usage(usage: &OpenCodeUsage, info: &OpenCodeInfo, cx: &App) -> Div {
        let mut panel = v_flex().w_full().min_w_0().flex_none().gap_1();
        if usage != &OpenCodeUsage::default() {
            panel = panel.child(
                Self::usage_section("opencode-step-usage", ui::t("Latest step"), cx).child(
                    Self::reported_counts([
                        (ui::t("Input"), usage.input.map(tokens)),
                        (ui::t("Output"), usage.output.map(tokens)),
                        (ui::t("Reasoning tokens"), usage.reasoning.map(tokens)),
                        (ui::t("Cached input"), usage.cache_read.map(tokens)),
                        (ui::t("Cache writes"), usage.cache_write.map(tokens)),
                        (
                            ui::t("Reported cost"),
                            usage.cost_usd.map(|amount| format!("{amount} USD")),
                        ),
                    ]),
                ),
            );
        }
        let Some(limits) = info.limits.as_ref().filter(|limits| {
            info.limit_scope.as_deref() == Some("workspace")
                && (limits.go.is_some() || !limits.budgets.is_empty())
        }) else {
            let note = match info.limit_scope.as_deref() {
                Some("thirdParty") => {
                    ui::t("Third-party plan limits are not reported by OpenCode.")
                }
                Some("unsupported") => {
                    ui::t("This OpenCode version does not report workspace limits.")
                }
                Some("unauthorized") => ui::t("This account cannot read usage limits."),
                _ => ui::t("Not reported"),
            };
            let title = if info.limit_scope.as_deref() == Some("thirdParty") {
                ui::t("Account quota")
            } else {
                ui::t("OpenCode workspace limits")
            };
            return panel.child(
                Self::usage_section("opencode-limit-unavailable", title, cx).child(
                    div()
                        .id("limit-note")
                        .role(gpui::Role::Label)
                        .aria_label(note)
                        .px_1p5()
                        .text_ui_sm(cx)
                        .text_color(cx.theme().colors().text_muted)
                        .child(note),
                ),
            );
        };
        if let Some(go) = &limits.go {
            panel = panel.child(
                Self::usage_section("opencode-go-limit", ui::t("OpenCode Go · Workspace"), cx)
                    .gap_2()
                    .children(
                        [
                            (ui::t("Rolling window"), &go.rolling),
                            (ui::t("Weekly"), &go.weekly),
                            (ui::t("Monthly"), &go.monthly),
                        ]
                        .into_iter()
                        .enumerate()
                        .map(|(index, (title, meter))| {
                            let title = if meter.limited {
                                format!("{title} · {}", ui::t("Blocked"))
                            } else {
                                title.to_owned()
                            };
                            Self::quota_window(
                                index,
                                &language_model::QuotaWindow {
                                    name: Some(title),
                                    duration_seconds: None,
                                    used_percent: meter.percent,
                                    resets_at: Some(meter.resets_at / 1000),
                                },
                                QuotaDisplay::UsedWithLabel,
                                cx,
                            )
                        }),
                    ),
            );
        }
        if !limits.budgets.is_empty() {
            panel = panel.child(
                Self::usage_section(
                    "opencode-console-budget",
                    ui::t("OpenCode Console · Monthly budgets"),
                    cx,
                )
                .gap_2()
                .children(limits.budgets.iter().enumerate().map(|(index, budget)| {
                    let mut scope = vec![
                        if budget.scope == "each" {
                            ui::t("Per member")
                        } else {
                            ui::t("Pooled")
                        },
                        if budget.per == "model" {
                            ui::t("Per model")
                        } else {
                            ui::t("Model set")
                        },
                        if budget.coverage == "all" {
                            ui::t("All services")
                        } else {
                            ui::t("Selected models")
                        },
                    ];
                    if budget.shared {
                        scope.push(ui::t("Shared budget"));
                    }
                    let name = scope.join(" · ");
                    v_flex()
                        .id(("opencode-budget", index))
                        .role(gpui::Role::Group)
                        .aria_label(name.clone())
                        .w_full()
                        .min_w_0()
                        .child(div().px_1p5().text_ui_sm(cx).child(name))
                        .child(Self::labeled_session_row(
                            "budget-spending",
                            ui::t("Spending"),
                            format!("{} / {} USD", budget.spent, budget.limit),
                        ))
                        .child(Self::labeled_session_row(
                            "budget-reset",
                            ui::t("Resets"),
                            local_time(budget.resets_at / 1000),
                        ))
                })),
            );
        }
        panel
    }

    fn claude_usage(accounting: &ClaudeAccounting, cx: &App) -> Div {
        let section = |id, title| Self::usage_section(id, title, cx);
        let totals = [
            ("claude-turn-usage", ui::t("Latest turn"), &accounting.turn),
            (
                "claude-cumulative-usage",
                ui::t("Session total"),
                &accounting.cumulative,
            ),
        ]
        .into_iter()
        .filter_map(|(id, title, usage)| {
            Some(section(id, title).child(Self::claude_counts(usage.as_ref()?)))
        });
        let models = accounting
            .models
            .iter()
            .enumerate()
            .map(|(index, (name, usage))| {
                v_flex()
                    .id(("claude-usage", index))
                    .w_full()
                    .min_w_0()
                    .py_1()
                    .gap_1()
                    .role(gpui::Role::Group)
                    .aria_label(name.clone())
                    .child(
                        div()
                            .px_1p5()
                            .id("model-name")
                            .tooltip(Tooltip::text(name.clone()))
                            .child(
                                Label::new(name.clone())
                                    .size(LabelSize::Small)
                                    .truncate_middle(),
                            ),
                    )
                    .child(Self::claude_counts(usage))
            });
        let mut observed = section("claude-limit", ui::t("Observed rate limit"));
        if let Some(limit) = &accounting.limit {
            let status = match limit.status.as_str() {
                "allowed" => ui::t("Allowed"),
                "allowed_warning" => ui::t("Allowed with warning"),
                "rejected" => ui::t("Declined"),
                _ => limit.status.as_str(),
            };
            observed = observed
                .child(Self::session_row(ui::t("Status"), status.to_owned()))
                .when_some(limit.rate_limit_type.as_deref(), |group, kind| {
                    let window = match kind {
                        "five_hour" => ui::t("5 hours").to_owned(),
                        "seven_day" => ui::t("Weekly").to_owned(),
                        _ => kind.replace('_', " "),
                    };
                    group.child(Self::session_row(ui::t("Usage window"), window))
                })
                .when_some(limit.utilization, |group, ratio| {
                    let value = format!("{:.2}", ratio * 100.);
                    let value = format!("{}%", value.trim_end_matches('0').trim_end_matches('.'));
                    group.child(
                        Self::session_row(ui::t("Used"), value.clone())
                            .id("observed-rate")
                            .role(gpui::Role::Label)
                            .aria_label(format!("{} · {value}", ui::t("Used"))),
                    )
                })
                .when_some(limit.resets_at, |group, seconds| {
                    group.child(Self::session_row(ui::t("Resets"), local_time(seconds)))
                });
        } else {
            observed = observed.child(
                div()
                    .px_1p5()
                    .child(Label::new(ui::t("Not reported")).size(LabelSize::Small)),
            );
        }
        let note = ui::t(
            "Only reported events are shown. Personal subscription balances cannot be queried.",
        );
        v_flex()
            .w_full()
            .min_w_0()
            .flex_none()
            .children(totals)
            .when(!accounting.models.is_empty(), |panel| {
                panel.child(section("claude-model-usage", ui::t("Usage by model")).children(models))
            })
            .child(observed)
            .child(
                div()
                    .px_1p5()
                    .py_1()
                    .text_ui_sm(cx)
                    .text_color(cx.theme().colors().text_muted)
                    .child(note),
            )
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

        let catalog = NativeCatalog::for_thread(&self.thread, cx);
        let limit = usage
            .and_then(|usage| usage.max_tokens)
            .filter(|limit| *limit > 0)
            .or_else(|| {
                model
                    .map(|model| model.max_token_count())
                    .filter(|limit| *limit > 0)
            })
            .or_else(|| catalog.as_ref()?.open_code_model.as_ref()?.context_window);
        let account = details.account.as_ref().or_else(|| thread.reported_quota());
        let snapshot = catalog
            .as_ref()
            .and_then(|catalog| catalog.quota.as_deref());
        let can_refresh =
            details.can_refresh || catalog.as_ref().is_some_and(|catalog| catalog.can_refresh);
        let loading = details.loading.is_some() || snapshot.is_some_and(|quota| quota.loading);
        let quota = if loading {
            Some(ui::t("Loading…").to_owned())
        } else if snapshot.is_some_and(|quota| {
            !quota.is_empty() && (quota.error.is_some() || !details.quota.is_empty())
        }) {
            Some(format!(
                "{} · {}",
                ui::t("Refresh quota"),
                ui::t("Failed to Update")
            ))
        } else if !details.quota.is_empty() {
            Some(details.quota.join("\n"))
        } else if let Some(error) = snapshot.and_then(|quota| quota.error) {
            Some(error.to_owned())
        } else if account.is_none()
            && agent_servers::NativeProvider::from_id(&self.agent_id).is_some()
        {
            Some(ui::t("Not reported").to_owned())
        } else if !can_refresh && account.is_none() {
            Some(ui::t("This provider does not report account limits.").to_owned())
        } else if account.is_some_and(|account| account.exhausted) {
            Some(ui::t("Quota exceeded").to_owned())
        } else if snapshot.is_some_and(|quota| !quota.is_empty()) {
            None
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
        let usage_details = agent_servers::SessionTools::for_thread(&self.thread, cx)
            .and_then(|tools| tools.facts.with(|state| state.turns.last()?.usage.clone()));
        let content = content
            .child(self.session_identity(cx))
            .when_some(catalog.as_ref(), |panel, catalog| {
                panel.child(
                    div()
                        .debug_selector(|| "native-configuration".into())
                        .px_1p5()
                        .text_ui_sm(cx)
                        .text_color(cx.theme().colors().text_muted)
                        .child(gpui::text!(catalog.configuration.clone())),
                )
            })
            .child(
                div()
                    .mx_1p5()
                    .my_1()
                    .h_px()
                    .flex_none()
                    .bg(cx.theme().colors().border_variant),
            )
            .child(self.render_context_usage(usage, details, cx))
            .when(self.predictions.reported_tokens > 0, |panel| {
                panel.child(
                    h_flex()
                        .px_1p5()
                        .gap_2()
                        .justify_between()
                        .child(
                            Label::new(ui::t("Prediction tokens this session"))
                                .size(LabelSize::Small)
                                .color(Color::Muted),
                        )
                        .child(
                            Label::new(tokens(self.predictions.reported_tokens))
                                .size(LabelSize::Small),
                        ),
                )
            })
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
            });
        if let Some(catalog) = &catalog
            && let (Some(usage), Some(info)) = (&catalog.open_code_usage, &catalog.open_code)
        {
            return content.child(Self::open_code_usage(usage, info, cx));
        }
        if let Some(accounting) = catalog
            .as_ref()
            .and_then(|catalog| catalog.accounting.as_deref())
        {
            return content.child(Self::claude_usage(accounting, cx));
        }
        content
            .when_some(usage_details, |panel, stats| {
                panel.children(
                    [
                        (ui::t("Latest request"), stats.last),
                        (ui::t("Session total"), stats.overall),
                    ]
                    .into_iter()
                    .filter_map(|(title, counts)| {
                        let rows = [
                            (ui::t("Total"), counts.total),
                            (ui::t("Input"), counts.input),
                            (ui::t("Output"), counts.output),
                            (ui::t("Cached input"), counts.cached),
                            (ui::t("Cache writes"), counts.cache_write),
                            (ui::t("Reasoning"), counts.reasoning),
                        ];
                        rows.iter().any(|(_, count)| count.is_some()).then(|| {
                            v_flex()
                                .flex_none()
                                .child(Self::section_heading(title, cx))
                                .children(rows.into_iter().filter_map(|(key, value)| {
                                    value.map(|count| Self::session_row(key, tokens(count)))
                                }))
                        })
                    }),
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
                            .child(div().flex_1())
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
                            )
                            .when(can_refresh, |row| {
                                row.child(
                                    div().debug_selector(|| "reload-quota".into()).child(
                                        IconButton::new("reload-quota", IconName::RotateCw)
                                            .icon_color(Color::Muted)
                                            .icon_size(IconSize::Small)
                                            .tab_index(0isize)
                                            .disabled(loading)
                                            .aria_label(ui::t("Refresh quota"))
                                            .tooltip(Tooltip::text(ui::t("Refresh quota")))
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.request_usage_refresh(cx)
                                            })),
                                    ),
                                )
                            }),
                    )
                    .when_some(snapshot.and_then(|quota| quota.read_at), |panel, time| {
                        panel.child(Self::session_row(
                            ui::t("Last successful query"),
                            local_time(time),
                        ))
                    })
                    .when(thread.reported_quota().is_some(), |panel| {
                        panel.child(
                            div().px_1p5().child(
                                Label::new(ui::t("Reported by the runtime"))
                                    .size(LabelSize::Small)
                                    .color(Color::Muted),
                            ),
                        )
                    })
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
                                            [
                                                (false, "quota-mode-false", ui::t("Remaining")),
                                                (true, "quota-mode-true", ui::t("Used")),
                                            ]
                                            .into_iter()
                                            .map(
                                                |(show_used, id, label)| {
                                                    Self::session_segment(
                                                        id,
                                                        label,
                                                        details.show_used == show_used,
                                                        cx,
                                                        cx.listener(move |this, _, _, cx| {
                                                            if let Some(details) = &mut this.details
                                                            {
                                                                details.show_used = show_used;
                                                                cx.notify();
                                                            }
                                                        }),
                                                    )
                                                },
                                            ),
                                        ),
                                )
                            })
                            .when(snapshot.is_none(), |card| {
                                card.children(account.windows.iter().enumerate().map(
                                    |(index, window)| {
                                        Self::quota_window(
                                            index,
                                            window,
                                            QuotaDisplay::Selected(details.show_used),
                                            cx,
                                        )
                                    },
                                ))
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
                    })
                    .when_some(snapshot, |panel, snapshot| {
                        panel.child(Self::native_limits(snapshot, details.show_used, cx))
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
    use gpui::TestAppContext;

    struct TestUsage(QuotaSnapshot, bool);

    struct TestClaudeUsage(agent_servers::ClaudeAccounting);

    struct TestOpenCodeUsage(OpenCodeUsage, OpenCodeInfo);

    impl Render for TestOpenCodeUsage {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            ThreadView::open_code_usage(&self.0, &self.1, cx)
        }
    }

    #[test]
    fn open_code_quota_rollover_does_not_lose_an_hour_between_frames() {
        let reset = 1924992000;
        let time = reset_time(reset, reset - 7200);
        assert_eq!(time, reset_time(reset, reset - 7199));
        assert!(time.ends_with(&ui::t("in {hours} h").replace("{hours}", "2")));
        assert!(reset_time(reset, reset).ends_with(ui::t("Expired · refresh to check")));
    }

    #[gpui::test]
    fn open_code_usage_displays_step_cache_cost_and_scoped_limits_at_320px(
        cx: &mut TestAppContext,
    ) {
        crate::conversation_view::tests::init_test(cx);
        let meter = |percent| {
            serde_json::json!({
                "percent":percent,"limited":false,"resetsAt":1924992000000_i64
            })
        };
        let info = serde_json::from_value(serde_json::json!({
            "limitScope":"workspace","limits":{
                "go":{"rolling":meter(17),"weekly":meter(38),"monthly":meter(89)},
                "budgets":[{"spent":3.25,"limit":25.5,"shared":true,"scope":"combined",
                    "per":"set","coverage":"all","resetsAt":1924992000000_i64}]
            }
        }))
        .expect("OpenCode limits");
        let usage = serde_json::from_value(serde_json::json!({
            "input":246,"output":72,"reasoning":37,"cacheRead":821,"cacheWrite":329,"costUsd":0.000002
        })).expect("OpenCode step");
        let (view, cx) = cx.add_window_view(|_, _| TestOpenCodeUsage(usage, info));
        cx.simulate_resize(gpui::size(px(320.), px(800.)));
        cx.simulate_accessibility_activation();
        cx.run_until_parked();
        let step = cx.debug_bounds("opencode-step-usage").expect("step");
        let go = cx.debug_bounds("opencode-go-limit").expect("Go");
        let console = cx.debug_bounds("opencode-console-budget").expect("Console");
        assert!(step.bottom() <= go.top() && go.bottom() <= console.top());
        assert!(console.right() <= px(320.));
        let tree = cx.update(|window, _| window.debug_a11y_tree_json().expect("usage tree"));
        assert!(tree.contains(ui::t("Reasoning tokens")));
        assert!(tree.contains(&format!("{} 17%", ui::t("Used"))));
        assert!(!tree.contains(&format!("{} · 37", ui::t("Reasoning"))));
        for label in [
            "246",
            "72",
            "37",
            "821",
            "329",
            "0.000002 USD",
            "17%",
            "38%",
            "89%",
            "3.25 / 25.5 USD",
        ] {
            assert!(tree.contains(label), "missing {label} in {tree}");
        }
        for (scope, label) in [
            ("workspace", ui::t("Not reported")),
            (
                "thirdParty",
                ui::t("Third-party plan limits are not reported by OpenCode."),
            ),
            (
                "unauthorized",
                ui::t("This account cannot read usage limits."),
            ),
            (
                "unsupported",
                ui::t("This OpenCode version does not report workspace limits."),
            ),
        ] {
            view.update(cx, |view, cx| {
                view.0 = Default::default();
                view.1.limits = None;
                view.1.limit_scope = Some(scope.to_owned());
                cx.notify();
            });
            cx.run_until_parked();
            let tree = cx.update(|window, _| window.debug_a11y_tree_json().expect("unavailable"));
            assert!(tree.contains(label), "missing {label} in {tree}");
            assert!(
                !tree.contains('%') && !tree.contains("USD") && !tree.contains(ui::t("Unlimited"))
            );
            assert!(cx.debug_bounds("opencode-go-limit").is_none());
        }
    }

    impl Render for TestClaudeUsage {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            ThreadView::claude_usage(&self.0, cx)
        }
    }

    #[gpui::test]
    fn claude_usage_separates_reported_counts_cost_and_rate_limit(cx: &mut TestAppContext) {
        crate::conversation_view::tests::init_test(cx);
        let usage = serde_json::from_value(serde_json::json!({
            "turn":{"input":12,"output":2,"cacheRead":321},
            "cumulative":{"input":170,"costUsd":0.0123},
            "models":{"first":{"cacheWrite":78},"second":{"costUsd":0.000004}},
            "limit":{"status":"allowed_warning","utilization":0.83,"rateLimitType":"five_hour"}
        }))
        .expect("valid Claude accounting fixture");
        let (view, cx) = cx.add_window_view(|_, _| TestClaudeUsage(usage));
        cx.simulate_resize(gpui::size(px(320.), px(800.)));
        cx.simulate_accessibility_activation();
        cx.run_until_parked();
        let turn = cx.debug_bounds("claude-turn-usage").expect("turn");
        let total = cx.debug_bounds("claude-cumulative-usage").expect("session");
        let models = cx.debug_bounds("claude-model-usage").expect("models");
        let limit = cx.debug_bounds("claude-limit").expect("observation");
        assert!(
            turn.bottom() <= total.top()
                && total.bottom() <= models.top()
                && models.bottom() <= limit.top()
        );
        assert!(models.right() <= px(320.));
        let tree = cx.update(|window, _| window.debug_a11y_tree_json().expect("accounting"));
        for label in [
            "321",
            "78",
            "0.0123 USD",
            "0.000004 USD",
            "first",
            "second",
            "83%",
        ] {
            assert!(tree.contains(label), "missing {label} in {tree}");
        }
        assert!(!tree.contains("17%") && !tree.contains("Unlimited"));
        view.update(cx, |view, cx| {
            view.0 = Default::default();
            cx.notify();
        });
        cx.run_until_parked();
        let empty = cx.update(|window, _| window.debug_a11y_tree_json().expect("empty"));
        assert!(!empty.contains("USD") && !empty.contains('%'));
        assert!(cx.debug_bounds("claude-turn-usage").is_none());
    }

    impl Render for TestUsage {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            ThreadView::native_limits(&self.0, self.1, cx)
        }
    }

    #[gpui::test]
    fn native_quota_shows_separate_buckets_without_guessing_account_status(
        cx: &mut TestAppContext,
    ) {
        crate::conversation_view::tests::init_test(cx);
        let snapshot = NativeCatalog::test_limits();
        assert!(!snapshot.exhausted);
        let (view, cx) = cx.add_window_view(|_, _| TestUsage(snapshot, false));
        cx.simulate_resize(gpui::size(px(320.), px(720.)));
        cx.simulate_accessibility_activation();
        cx.run_until_parked();
        let main = cx
            .debug_bounds("quota-bucket-codex")
            .expect("primary account");
        let other = cx
            .debug_bounds("quota-bucket-other")
            .expect("other product");
        assert!(main.bottom() <= other.top());
        assert!(cx.debug_bounds("quota-window-370m").is_some());
        let tree = cx.update(|window, _| window.debug_a11y_tree_json().expect("rendered quotas"));
        for label in [
            "Main · codex",
            "Other workload · other",
            "55%",
            "75%",
            "7.25",
        ] {
            assert!(tree.contains(label), "missing {label} in {tree}");
        }
        assert!(!tree.contains("Unlimited"));
        view.update(cx, |view, cx| {
            view.1 = true;
            cx.notify();
        });
        cx.run_until_parked();
        let updated = cx.update(|window, _| window.debug_a11y_tree_json().expect("used quotas"));
        for label in ["45%", "25%", "100%"] {
            assert!(updated.contains(label), "missing {label}");
        }
    }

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
