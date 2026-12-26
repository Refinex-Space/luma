use super::*;
use crate::humanize_token_count;
use agent_settings::UserAgentsMd;
use gpui::{anchored, deferred, point};

impl ThreadView {
    pub(super) fn render_token_usage(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let thread = self.thread.read(cx);
        let cost = thread.cost().map(|cost| {
            let precision = if cost.amount > 0.0 && cost.amount < 0.01 {
                4
            } else {
                2
            };
            format!("{:.prec$} {}", cost.amount, cost.currency, prec = precision)
        });
        let usage = thread.token_usage().cloned().unwrap_or_default();
        let capacity = usage.max_tokens.filter(|size| *size > 0);
        let Some((used, total)) = usage.used_tokens.zip(capacity) else {
            let label = [
                usage.used_tokens.map(|count| {
                    let template = if count == 1 {
                        ui::t("{count} token used")
                    } else {
                        ui::t("{count} tokens used")
                    };
                    template.replace("{count}", &humanize_token_count(count))
                }),
                capacity.map(|count| {
                    ui::t("{count} token window").replace("{count}", &humanize_token_count(count))
                }),
                cost,
            ]
            .into_iter()
            .flatten()
            .join(" · ");
            let catalog = agent_servers::NativeCatalog::for_thread(&self.thread, cx);
            let quota = catalog
                .as_ref()
                .is_some_and(|catalog| catalog.can_refresh || catalog.quota.is_some());
            let accounting = catalog.as_ref().is_some_and(|catalog| {
                catalog.accounting.is_some() || catalog.open_code_usage.is_some()
            });
            return (quota || accounting || !label.is_empty()).then(|| {
                let title = if label.is_empty() && accounting {
                    ui::t("Usage").to_owned()
                } else if label.is_empty() {
                    ui::t("Account quota").to_owned()
                } else {
                    label
                };
                h_flex()
                    .debug_selector(|| "agent-account-usage".into())
                    .child(
                        IconButton::new("account-usage", IconName::AgentActivity)
                            .size(ButtonSize::Medium)
                            .tab_index(0isize)
                            .icon_size(IconSize::Small)
                            .icon_color(Color::Muted)
                            .aria_label(title.clone())
                            .tooltip(Tooltip::text(title))
                            .on_click(cx.listener(|this, _, _, cx| this.open_session_usage(cx))),
                    )
                    .into_any_element()
            });
        };

        let native = self.as_native_thread(cx);
        let native = native.as_ref().map(|thread| thread.read(cx));
        let split = native.and_then(|thread| {
            let model = thread
                .model()
                .filter(|model| model.supports_split_token_display())?;
            Some([
                SplitUsage {
                    name: ui::t("Input:"),
                    icon: IconName::ArrowUp,
                    used: usage.input_tokens,
                    limit: thread.input_token_capacity().or(capacity),
                },
                SplitUsage {
                    name: ui::t("Output:"),
                    icon: IconName::ArrowDown,
                    used: usage.output_tokens,
                    limit: model.max_output_tokens().or(usage.max_output_tokens),
                },
            ])
        });
        let project_entry_ids = native
            .map(|thread| {
                let project_context = thread.project_context().read(cx);
                project_context
                    .rules_files()
                    .chain(project_context.memory_file.iter())
                    .map(|file| ProjectEntryId::from_usize(file.project_entry_id))
                    .collect()
            })
            .unwrap_or_default();
        let global_agents_md_loaded = UserAgentsMd::global(cx)
            .and_then(|md| md.content())
            .is_some();

        let ratio = used as f32 / total as f32;
        let percentage =
            ui::t("{percent}% used").replace("{percent}", &(ratio * 100.).round().to_string());
        let counts = ui::t("{used} tokens used / {total} total")
            .replace("{used}", &used.to_string())
            .replace("{total}", &total.to_string());
        let counts = format!("{counts} · {}", ui::t("Reported by the runtime"));
        let ring = |ratio: f32| {
            let color = if ratio >= 0.85 {
                cx.theme().status().warning
            } else {
                cx.theme().colors().icon_accent
            };
            // At low usage the track itself is the only visible target.
            let track = ui::utils::ensure_minimum_contrast(
                cx.theme().colors().text_muted,
                cx.theme().colors().editor_background,
                45.0,
            );
            CircularProgress::new(ratio.clamp(0., 1.), 1., px(16.), cx)
                .bg_color(track)
                .stroke_width(px(2.))
                .progress_color(color)
        };
        let button = ButtonLike::new("context-usage")
            .size(ButtonSize::Medium)
            .tab_index(0isize)
            .aria_label(format!("{} · {}", ui::t("Context window"), ui::t("Usage")))
            .aria_description(format!("{percentage}, {counts}"))
            .on_click(cx.listener(|this, _, _, cx| this.open_session_usage(cx)));
        let button = if let Some(split) = &split {
            button.children(split.iter().map(|part| {
                let ratio = part
                    .limit
                    .filter(|limit| *limit > 0)
                    .map_or(0., |limit| part.used as f32 / limit as f32);
                h_flex()
                    .gap_0p5()
                    .child(
                        Icon::new(part.icon)
                            .size(IconSize::XSmall)
                            .color(Color::Muted),
                    )
                    .child(ring(ratio))
            }))
        } else {
            button.child(ring(ratio))
        };

        Some(
            TokenUsageIndicator {
                button,
                tooltip: TokenUsageTooltip {
                    ratio,
                    percentage,
                    counts,
                    split,
                    cost,
                    global_agents_md_loaded,
                    project_entry_ids,
                    workspace: self.workspace.clone(),
                },
            }
            .into_any_element(),
        )
    }
}

#[derive(Default)]
struct TooltipHover {
    over_ring: bool,
    over_card: bool,
    visible: bool,
    pending: Option<Task<()>>,
}

impl TooltipHover {
    fn update_visibility(&mut self, cx: &mut Context<Self>) {
        self.pending.take();
        let visible = self.over_ring || self.over_card;
        if visible == self.visible {
            return;
        }
        // Give the pointer time to cross the gap without covering the editor with a hitbox.
        let delay = if visible { 350 } else { 250 };
        self.pending = Some(cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(delay))
                .await;
            this.update(cx, |this, cx| {
                this.visible = visible;
                cx.notify();
            })
            .log_err();
        }));
    }

    fn dismiss(&mut self, cx: &mut Context<Self>) {
        self.pending.take();
        self.over_card = false;
        if self.visible {
            self.visible = false;
            cx.notify();
        }
    }
}

#[derive(IntoElement)]
struct TokenUsageIndicator {
    button: ButtonLike,
    tooltip: TokenUsageTooltip,
}

impl RenderOnce for TokenUsageIndicator {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let hover = window.use_state(cx, |_, _| TooltipHover::default());
        let visible = hover.read(cx).visible;
        h_flex()
            .id("context-indicator")
            .debug_selector(|| "agent-context-indicator".into())
            .relative()
            .flex_none()
            .on_hover({
                let hover = hover.clone();
                move |over, _, cx| {
                    hover.update(cx, |hover, cx| {
                        hover.over_ring = *over;
                        hover.update_visibility(cx);
                    });
                }
            })
            .on_any_mouse_down({
                let hover = hover.clone();
                move |_, _, cx| hover.update(cx, TooltipHover::dismiss)
            })
            .child(self.button)
            .when(visible, |trigger| {
                let tooltip = self.tooltip.render(hover, window, cx);
                // Anchor at the measured trigger center, including when it contains two rings.
                trigger.child(
                    div()
                        .absolute()
                        .size_0()
                        .left(relative(0.5))
                        .top_0()
                        .child(deferred(
                            anchored()
                                .anchor(gpui::Anchor::BottomCenter)
                                .offset(point(px(0.), px(-6.)))
                                .snap_to_window_with_margin(px(8.))
                                .child(tooltip),
                        )),
                )
            })
    }
}

struct SplitUsage {
    name: &'static str,
    icon: IconName,
    used: u64,
    limit: Option<u64>,
}

struct TokenUsageTooltip {
    ratio: f32,
    percentage: String,
    counts: String,
    split: Option<[SplitUsage; 2]>,
    cost: Option<String>,
    global_agents_md_loaded: bool,
    project_entry_ids: Vec<ProjectEntryId>,
    workspace: WeakEntity<Workspace>,
}

impl TokenUsageTooltip {
    fn render(self, hover: Entity<TooltipHover>, window: &Window, cx: &App) -> impl IntoElement {
        let margin = px(8.) + window.client_inset().unwrap_or_default();
        let viewport = window.viewport_size();
        let warning = self.ratio >= 0.85;
        let progress = if warning {
            cx.theme().status().warning
        } else {
            cx.theme().colors().icon_accent
        };
        let separator = cx.theme().colors().border_variant;
        let rules_count = self.project_entry_ids.len();

        v_flex()
            .id("context-tooltip")
            .debug_selector(|| "agent-context-tooltip".into())
            .occlude()
            .on_hover({
                let hover = hover.clone();
                move |over, _, cx| {
                    hover.update(cx, |hover, cx| {
                        hover.over_card = *over;
                        hover.update_visibility(cx);
                    });
                }
            })
            .on_mouse_down_out(move |_, _, cx| hover.update(cx, TooltipHover::dismiss))
            .elevation_2(cx)
            .font_ui(cx)
            .flex_none()
            .w(rems(17.5))
            .max_w((viewport.width - margin * 2.).max(px(0.)))
            .max_h((viewport.height - margin * 2.).max(px(0.)))
            .overflow_x_hidden()
            .overflow_y_scroll()
            .py_2p5()
            .px_3()
            .gap_1p5()
            .child(
                h_flex()
                    .w_full()
                    .flex_wrap()
                    .justify_between()
                    .gap_1()
                    .child(Label::new(ui::t("Context window")).weight(gpui::FontWeight::SEMIBOLD))
                    .child(
                        Label::new(self.percentage)
                            .weight(gpui::FontWeight::MEDIUM)
                            .when(warning, |label| label.color(Color::Warning)),
                    ),
            )
            .child(
                div().h(px(4.)).w_full().rounded_full().bg(separator).child(
                    div()
                        .h_full()
                        .rounded_full()
                        .w(relative(self.ratio.clamp(0., 1.)))
                        .bg(progress),
                ),
            )
            .child(Label::new(self.counts).color(Color::Muted))
            .when(self.split.is_some() || self.cost.is_some(), |card| {
                let row = |name, value| {
                    h_flex()
                        .justify_between()
                        .flex_wrap()
                        .gap_1()
                        .child(Label::new(name).size(LabelSize::Small).color(Color::Muted))
                        .child(Label::new(value).size(LabelSize::Small))
                };
                card.child(
                    v_flex()
                        .border_t_1()
                        .border_color(separator)
                        .pt_1p5()
                        .gap_0p5()
                        .children(self.split.into_iter().flatten().map(|part| {
                            let limit = part
                                .limit
                                .filter(|limit| *limit > 0)
                                .map(humanize_token_count)
                                .unwrap_or_else(|| "—".to_owned());
                            row(
                                part.name,
                                format!("{} / {limit}", humanize_token_count(part.used)),
                            )
                        }))
                        .when_some(self.cost, |list, cost| list.child(row(ui::t("Cost"), cost))),
                )
            })
            .when(self.global_agents_md_loaded || rules_count > 0, |card| {
                let icon = || {
                    Icon::new(IconName::ArrowUpRight)
                        .size(IconSize::XSmall)
                        .color(Color::Muted)
                };
                card.child(
                    v_flex()
                        .pt_1p5()
                        .gap_0p5()
                        .border_t_1()
                        .border_color(separator)
                        .child(
                            Label::new(ui::t("Rules"))
                                .size(LabelSize::Small)
                                .color(Color::Muted),
                        )
                        .when(self.global_agents_md_loaded, |list| {
                            let workspace = self.workspace.clone();
                            list.child(
                                Button::new("open-global-agents-md", ui::t("1 global rule"))
                                    .end_icon(icon())
                                    .on_click(move |_, window, cx| {
                                        workspace
                                            .update(cx, |workspace, cx| {
                                                crate::agent_panel::open_global_rules(
                                                    workspace, window, cx,
                                                );
                                            })
                                            .log_err();
                                    }),
                            )
                        })
                        .when(rules_count > 0, |list| {
                            let template = if rules_count == 1 {
                                ui::t("{count} project rule")
                            } else {
                                ui::t("{count} project rules")
                            };
                            list.child(
                                Button::new(
                                    "open-project-rules",
                                    template.replace("{count}", &rules_count.to_string()),
                                )
                                .end_icon(icon())
                                .on_click(move |_, window, cx| {
                                    self.workspace
                                        .update(cx, |workspace, cx| {
                                            let project = workspace.project().read(cx);
                                            let paths = self
                                                .project_entry_ids
                                                .iter()
                                                .filter_map(|id| project.path_for_entry(*id, cx))
                                                .collect::<Vec<_>>();
                                            for path in paths {
                                                workspace
                                                    .open_path(path, None, true, window, cx)
                                                    .detach_and_log_err(cx);
                                            }
                                        })
                                        .log_err();
                                }),
                            )
                        }),
                )
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use acp_thread::StubAgentConnection;
    use gpui::{TestAppContext, point, size};
    use workspace::MultiWorkspace;

    #[gpui::test]
    async fn context_indicator_opens_above_and_stays_reachable(cx: &mut TestAppContext) {
        crate::conversation_view::tests::init_test(cx);
        cx.update(|cx| {
            agent::ThreadStore::init_global(cx);
            LanguageModelRegistry::test(cx);
        });
        let project = Project::test(fs::FakeFs::new(cx.executor()), [], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
        cx.simulate_resize(size(px(1200.), px(800.)));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());
        let panel = workspace.update_in(cx, |workspace, window, cx| {
            let panel = cx.new(|cx| AgentPanel::new(workspace, window, cx));
            workspace.add_panel(panel.clone(), window, cx);
            workspace.focus_panel::<AgentPanel>(window, cx);
            panel
        });
        crate::test_support::open_thread_with_connection(&panel, StubAgentConnection::new(), cx);
        let thread = panel.read_with(cx, |panel, cx| {
            panel.active_agent_thread(cx).expect("thread")
        });
        thread.update(cx, |thread, cx| {
            thread.update_usage(acp_v2::UsageUpdate::new().used(502_000).size(828_000), cx);
        });
        cx.run_until_parked();
        cx.simulate_accessibility_activation();
        let focus = cx.update(|window, cx| window.focused(cx));
        let ring = cx.debug_bounds("agent-context-indicator").expect("ring");
        assert!(cx.debug_bounds("agent-context-tooltip").is_none());
        cx.simulate_mouse_move(ring.center(), None, Default::default());
        cx.run_until_parked();
        cx.executor().advance_clock(Duration::from_secs(1));
        cx.run_until_parked();
        let tip = cx
            .debug_bounds("agent-context-tooltip")
            .expect("visible tooltip");
        assert!(
            tip.bottom() <= ring.top(),
            "{tip:?} should open above {ring:?}"
        );
        assert!(
            (tip.center().x - ring.center().x).abs() <= px(1.)
                || (tip.right() == px(1192.)
                    && tip.left() < ring.left()
                    && tip.right() > ring.right()),
            "{tip:?} vs {ring:?}"
        );
        assert_eq!(cx.update(|window, cx| window.focused(cx)), focus);
        let tree = cx.update(|window, _| window.debug_a11y_tree_json().expect("rendered thread"));
        for text in [
            "Context window",
            "61% used",
            "502000 tokens used / 828000 total",
            "Reported by the runtime",
        ] {
            assert!(tree.contains(text), "missing {text}");
        }

        let gap = point(ring.center().x, (ring.top() + tip.bottom()) / 2.);
        cx.simulate_mouse_move(gap, None, Default::default());
        cx.run_until_parked();
        cx.executor().advance_clock(Duration::from_millis(60));
        cx.simulate_mouse_move(tip.center(), None, Default::default());
        cx.run_until_parked();
        cx.executor().advance_clock(Duration::from_secs(1));
        cx.run_until_parked();
        assert_eq!(cx.debug_bounds("agent-context-tooltip"), Some(tip));
        cx.simulate_mouse_move(point(px(8.), px(8.)), None, Default::default());
        cx.run_until_parked();
        cx.executor().advance_clock(Duration::from_secs(1));
        cx.run_until_parked();
        assert!(cx.debug_bounds("agent-context-tooltip").is_none());
        cx.simulate_click(ring.center(), Default::default());
        cx.run_until_parked();
        assert!(cx.debug_bounds("session-usage").is_some());
    }
}
