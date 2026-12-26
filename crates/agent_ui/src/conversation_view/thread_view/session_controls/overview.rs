use super::*;

impl ThreadView {
    fn session_workspace(&self, cx: &Context<Self>) -> Option<Div> {
        let thread = self.thread.read(cx);
        let project = thread.project().read(cx);
        let name = project.worktree_root_names(cx).join(", ");
        if name.is_empty() {
            return None;
        }
        let repository = project.active_repository(cx);
        let branch = repository.as_ref().and_then(|repo| {
            repo.read(cx)
                .branch
                .as_ref()
                .map(|branch| branch.name().to_string())
        });
        let label = match branch {
            Some(branch) => format!("{name} · {branch}"),
            None => name,
        };
        let stats = thread.action_log().read(cx).diff_stats(cx);
        let changed = stats.lines_added > 0 || stats.lines_removed > 0;
        Some(
            v_flex()
                .flex_none()
                .gap_1()
                .child(Self::section_heading(ui::t("Workspace"), cx))
                .child(
                    h_flex()
                        .id("session-project")
                        .min_w_0()
                        .gap_2()
                        .px_1p5()
                        .h_7()
                        .tooltip(Tooltip::text(label.clone()))
                        .child(
                            Icon::new(if repository.is_some() {
                                IconName::GitBranch
                            } else {
                                IconName::Folder
                            })
                            .size(IconSize::Medium)
                            .color(Color::Muted),
                        )
                        .child(div().flex_1().min_w_0().child(Label::new(label).truncate()))
                        .when(changed, |row| {
                            row.child(ui::DiffStat::new(
                                "session-stat",
                                stats.lines_added as usize,
                                stats.lines_removed as usize,
                            ))
                        }),
                ),
        )
    }

    fn session_sources(&self, details: &SessionDetails, cx: &Context<Self>) -> Option<Div> {
        let thread = self.thread.read(cx);
        let mut sources = Vec::new();
        let mut image_number = 0;
        for (index, entry) in thread.entries().iter().enumerate() {
            let Some(message) = entry.user_message() else {
                continue;
            };
            for block in message.content.blocks() {
                if let Some((image, _)) = block.image() {
                    image_number += 1;
                    sources.push((
                        index,
                        ui::t("Image {number}").replace("{number}", &image_number.to_string()),
                        Some(image.clone()),
                    ));
                } else if let Some(link) = block.resource_link() {
                    sources.push((index, link.name.to_string(), None));
                }
            }
        }
        let count = sources.len();
        if count == 0 {
            return None;
        }
        let visible = if details.show_sources { count } else { 3 };
        Some(
            v_flex()
                .flex_none()
                .gap(px(2.))
                .child(Self::section_heading(ui::t("Session sources"), cx))
                .children(sources.into_iter().enumerate().rev().take(visible).map(
                    |(id, (index, label, image))| {
                        ButtonLike::new(("session-source", id))
                            .height(rems_from_px(30_f32).into())
                            .full_width()
                            .tab_index(0isize)
                            .aria_label(label.clone())
                            .tooltip(Tooltip::text(ui::t("Jump to message")))
                            .child(
                                h_flex()
                                    .w_full()
                                    .min_w_0()
                                    .gap_2()
                                    .text_left()
                                    .child(
                                        div()
                                            .size_5()
                                            .rounded_sm()
                                            .overflow_hidden()
                                            .flex_none()
                                            .map(|slot| match image {
                                                Some(image) => slot.child(
                                                    img(image)
                                                        .size_full()
                                                        .object_fit(ObjectFit::Cover),
                                                ),
                                                None => slot.child(
                                                    Icon::new(IconName::FileTextOutlined)
                                                        .size(IconSize::Medium)
                                                        .color(Color::Muted),
                                                ),
                                            }),
                                    )
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .child(Label::new(label).truncate()),
                                    ),
                            )
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if this
                                    .thread
                                    .read(cx)
                                    .entries()
                                    .get(index)
                                    .and_then(|entry| entry.user_message())
                                    .is_some()
                                {
                                    this.scroll_to_entry(index, cx);
                                }
                            }))
                    },
                ))
                .when(count > 3, |area| {
                    area.child(
                        Button::new(
                            "toggle-sources",
                            if details.show_sources {
                                ui::t("Show fewer sources").to_owned()
                            } else {
                                ui::t("View all {count} sources")
                                    .replace("{count}", &count.to_string())
                            },
                        )
                        .label_size(LabelSize::Small)
                        .color(Color::Muted)
                        .aria_expanded(details.show_sources)
                        .tab_index(0isize)
                        .on_click(cx.listener(|this, _, _, cx| {
                            if let Some(details) = this.details.as_mut() {
                                details.show_sources = !details.show_sources;
                                cx.notify();
                            }
                        })),
                    )
                }),
        )
    }

    pub(super) fn render_overview(
        &self,
        content: Stateful<Div>,
        details: &SessionDetails,
        cx: &Context<Self>,
    ) -> Stateful<Div> {
        let thread = self.thread.read(cx);
        let connection = thread.connection();
        let native = self.as_native_thread(cx);
        let selected = |category| {
            self.config_options_view
                .as_ref()
                .and_then(|config| config.read(cx).selected_label(category))
        };
        let capabilities = self.session_capabilities.read();
        let catalog = agent_servers::NativeCatalog::for_thread(&self.thread, cx);
        let open_code = catalog
            .as_ref()
            .and_then(|catalog| catalog.open_code.as_ref());
        let mode = selected(acp_v2::SessionConfigOptionCategory::Mode)
            .or_else(|| {
                let mode = catalog.as_ref()?.claude_mode.as_deref()?;
                Some(agent_servers::NativeCatalog::claude_mode_label(mode).to_owned())
            })
            .or_else(|| self.current_mode_id(cx).map(|mode| mode.to_string()));
        let pending = self.message_queue.len();
        let mut panel = content
            .child(self.session_identity(cx))
            .when_some(
                selected(acp_v2::SessionConfigOptionCategory::ThoughtLevel),
                |panel, effort| panel.child(Self::session_row(ui::t("Reasoning"), effort)),
            )
            .when_some(mode, |panel, mode| {
                if open_code.is_some() {
                    return panel.child(Self::labeled_session_row(
                        "session-agent",
                        ui::t("Agent"),
                        mode,
                    ));
                }
                let profile = native.as_ref().and_then(|_| {
                    let id = agent_settings::AgentProfileId(mode.as_str().into());
                    AgentSettings::get_global(cx)
                        .profiles
                        .get(&id)
                        .map(|profile| {
                            crate::profile_selector::profile_display_name(&id, &profile.name)
                                .to_string()
                        })
                });
                panel.child(Self::session_row(ui::t("Mode"), profile.unwrap_or(mode)))
            })
            .when_some(
                catalog
                    .as_ref()
                    .and_then(|catalog| catalog.open_code_model.as_ref()),
                |panel, model| {
                    panel
                        .child(Self::labeled_session_row(
                            "session-provider",
                            ui::t("Provider"),
                            model.provider_id.clone(),
                        ))
                        .when_some(model.model_id.as_ref(), |panel, id| {
                            panel.child(Self::labeled_session_row(
                                "session-model-id",
                                ui::t("Model ID"),
                                id.clone(),
                            ))
                        })
                        .when_some(
                            selected(acp_v2::SessionConfigOptionCategory::ModelConfig),
                            |panel, variant| {
                                panel.child(Self::labeled_session_row(
                                    "session-variant",
                                    ui::t("Variant"),
                                    variant,
                                ))
                            },
                        )
                        .when_some(model.context_window, |panel, size| {
                            panel.child(Self::labeled_session_row(
                                "session-window",
                                ui::t("Context window"),
                                ui::utils::format_number_with_commas(size.into()),
                            ))
                        })
                        .when(!model.input.is_empty(), |panel| {
                            panel.child(Self::labeled_session_row(
                                "session-input",
                                ui::t("Input types"),
                                model.input.join(", "),
                            ))
                        })
                        .when(!model.output.is_empty(), |panel| {
                            panel.child(Self::labeled_session_row(
                                "session-output",
                                ui::t("Output types"),
                                model.output.join(", "),
                            ))
                        })
                },
            )
            .when_some(
                catalog.as_ref().and_then(|catalog| catalog.delivery),
                |panel, delivery| {
                    panel.child(Self::labeled_session_row(
                        "session-delivery",
                        ui::t("Delivery"),
                        delivery.to_owned(),
                    ))
                },
            )
            .child(div().px_1p5().child(self.render_enhancement_settings(cx)));
        if native.is_none() && agent_servers::NativeProvider::from_id(&self.agent_id).is_none() {
            let features = [
                (connection.supports_load_session(), ui::t("History")),
                (connection.supports_resume_session(), ui::t("Resume")),
                (
                    connection.supports_session_fork(thread.session_id()),
                    ui::t("Fork"),
                ),
                (
                    connection.supports_steering(thread.session_id()),
                    ui::t("Steer now"),
                ),
                (capabilities.supports_images(), ui::t("Images")),
            ]
            .into_iter()
            .filter_map(|(enabled, name)| enabled.then_some(name))
            .join(" · ");
            if !features.is_empty() {
                panel = panel.child(Self::session_row(ui::t("Capabilities"), features));
            }
        }
        let commands = capabilities.available_commands().len();
        let skills = capabilities.available_skills().len();
        let resources = match (commands, skills) {
            (_, 0) => (ui::t("Commands"), commands.to_string()),
            (0, _) => (ui::t("Skills"), skills.to_string()),
            _ => (ui::t("Commands · Skills"), format!("{commands} · {skills}")),
        };
        panel
            .children(self.session_workspace(cx))
            .child(
                h_flex()
                    .px_1p5()
                    .justify_between()
                    .child(
                        Label::new(ui::t("Follow agent"))
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                    )
                    .child(self.render_follow_toggle(cx)),
            )
            .when_some(
                selected(acp_v2::SessionConfigOptionCategory::Speed),
                |panel, speed| panel.child(Self::session_row(ui::t("Response speed"), speed)),
            )
            .when_some(catalog, |panel, catalog| {
                panel.child(
                    div()
                        .px_1p5()
                        .text_ui_sm(cx)
                        .text_color(cx.theme().colors().text_muted)
                        .child(gpui::text!(catalog.configuration)),
                )
            })
            .children(self.session_operations(&details.operations, cx))
            .when(pending > 0, |panel| {
                panel.child(
                    Self::detail_action(
                        "session-queue",
                        IconName::QueueMessage,
                        ui::t("In Queue"),
                        pending.to_string(),
                        IconName::ChevronRight,
                    )
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.queue_expanded = true;
                        this.details = None;
                        this.message_editor.focus_handle(cx).focus(window, cx);
                        cx.notify();
                    })),
                )
            })
            .when(commands + skills > 0, |panel| {
                panel.child(
                    Self::detail_action(
                        "session-resources",
                        IconName::AgentSkill,
                        resources.0,
                        resources.1,
                        IconName::ChevronRight,
                    )
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.select_session_section(SessionSection::Context, cx)
                    })),
                )
            })
            .when(thread.subagents().next().is_some(), |panel| {
                panel
                    .child(Self::section_heading(ui::t("Subagents"), cx))
                    .children(thread.subagents().enumerate().map(|(index, child)| {
                        let child = child.read(cx);
                        let session = child.session_id().clone();
                        let label = if child.had_error() {
                            ui::t("Failed")
                        } else {
                            match child.status() {
                                ThreadStatus::Idle => ui::t("Completed"),
                                ThreadStatus::Generating => ui::t("Running"),
                                ThreadStatus::Unconfirmed => ui::t("Activity unconfirmed"),
                            }
                        };
                        Self::detail_action(
                            ("session-child", index),
                            IconName::Thread,
                            subagent_label(child),
                            label,
                            IconName::ChevronRight,
                        )
                        .on_click(cx.listener(
                            move |this, _, window, cx| {
                                this.server_view
                                    .update(cx, |view, cx| {
                                        view.navigate_to_thread(session.clone(), window, cx)
                                    })
                                    .log_err();
                            },
                        ))
                    }))
            })
            .children(self.session_sources(details, cx))
    }

    pub(super) fn render_change_actions(
        &self,
        content: Stateful<Div>,
        cx: &Context<Self>,
    ) -> Stateful<Div> {
        let capabilities = self.session_capabilities.read();
        let thread = self.thread.read(cx);
        let changed = thread.action_log().read(cx).changed_buffers(cx).count();
        content
            .child(Self::section_heading(ui::t("Changes and checks"), cx))
            .children(self.session_workspace(cx))
            .children(self.session_facts(cx))
            .when(changed > 0, |panel| {
                panel.child(
                    Self::detail_action(
                        "session-changes",
                        IconName::FileDiff,
                        ui::t("Review Changes"),
                        changed.to_string(),
                        IconName::ArrowUpRight,
                    )
                    .on_click(|_, window, cx| window.dispatch_action(Box::new(OpenAgentDiff), cx)),
                )
            })
            .child(Self::section_heading(ui::t("Quick actions"), cx))
            .children(
                [
                    PromptLocalCommand::Review,
                    PromptLocalCommand::Test,
                    PromptLocalCommand::Debug,
                    PromptLocalCommand::Quality,
                    PromptLocalCommand::Database,
                    PromptLocalCommand::Verify,
                ]
                .into_iter()
                .filter(|command| match command {
                    PromptLocalCommand::Verify => self.browser_available(cx),
                    PromptLocalCommand::Database => {
                        cx.build_action("database::ToggleFocus", None).is_ok()
                    }
                    PromptLocalCommand::Quality => {
                        cx.build_action("code_quality::ToggleFocus", None).is_ok()
                    }
                    _ => true,
                })
                .map(|command| {
                    let name = command.keyword();
                    let shortcut = if capabilities.claims_keyword(name) {
                        String::new()
                    } else {
                        format!("/{name}")
                    };
                    div()
                        .w_full()
                        .flex_none()
                        .debug_selector(move || format!("session-action-{name}"))
                        .child(
                            Self::detail_action(
                                name,
                                command.icon(),
                                command.label(),
                                shortcut,
                                IconName::ChevronRight,
                            )
                            .tooltip(Tooltip::text(command.description()))
                            .on_click(cx.listener(
                                move |this, _, window, cx| match command {
                                    PromptLocalCommand::Database => {
                                        this.open_integration("database::ToggleFocus", window, cx)
                                    }
                                    PromptLocalCommand::Quality => this.open_integration(
                                        "code_quality::ToggleFocus",
                                        window,
                                        cx,
                                    ),
                                    _ => this.toggle_checks(command, window, cx),
                                },
                            )),
                        )
                }),
            )
            .children(self.render_recent_activity(cx))
    }
}
