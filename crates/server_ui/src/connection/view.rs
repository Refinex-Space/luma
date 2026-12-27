use super::*;

fn pick(editor: &Entity<Editor>, id: &'static str, cx: &App) -> impl IntoElement + use<> {
    let editor = editor.clone();
    h_flex()
        .flex_1()
        .min_w_0()
        .gap_1()
        .child(input(&editor, cx))
        .child(
            IconButton::new(id, IconName::FolderOpen)
                .tooltip(Tooltip::text(t("Choose file…")))
                .on_click(move |_, window, cx| {
                    let choice = cx.prompt_for_paths(PathPromptOptions {
                        files: true,
                        directories: false,
                        multiple: false,
                        prompt: Some(t("Choose file…").into()),
                    });
                    let editor = editor.downgrade();
                    window
                        .spawn(cx, async move |cx| {
                            if let Some(paths) = choice.await??
                                && let Some(path) = paths.first().and_then(|p| p.to_str())
                            {
                                editor.update_in(cx, |editor, window, cx| {
                                    editor.set_text(path.to_owned(), window, cx)
                                })?;
                            }
                            anyhow::Ok(())
                        })
                        .detach_and_log_err(cx);
                }),
        )
}
fn row(label: &'static str, content: impl IntoElement) -> impl IntoElement {
    h_flex()
        .w_full()
        .flex_none()
        .gap_2()
        .child(
            div()
                .flex_none()
                .w(px(114.))
                .child(Label::new(label).color(Color::Muted)),
        )
        .child(content)
}
fn section() -> Div {
    v_flex().gap_2().w_full().min_w_0().flex_none()
}

impl ConnectionForm {
    fn connection_fields(&self, cx: &Context<Self>) -> Div {
        let mut fields = section();
        let auth = self.draft.auth;
        if !self.quick {
            fields = fields.child(row(
                t("Group"),
                groups::picker(&self.panel, &self.group, cx),
            ));
        }
        if !self.quick {
            fields = fields.child(row(t("Name"), input(&self.name, cx)))
        }
        fields = fields.child(row(
            t("Host"),
            h_flex()
                .flex_1()
                .min_w_0()
                .gap_1()
                .child(input(&self.address, cx))
                .child(
                    Button::new("parse", t("Parse"))
                        .tooltip(Tooltip::text(t("Fill fields from an SSH command")))
                        .on_click(cx.listener(|form, _, window, cx| form.parse(window, cx))),
                ),
        ));
        fields = fields.child(row(
            t("Username"),
            h_flex()
                .flex_1()
                .min_w_0()
                .gap_2()
                .child(input(&self.user, cx))
                .when(auth != Auth::Alias, |r| {
                    r.child(Label::new(t("Port")).color(Color::Muted))
                        .child(h_flex().w_20().child(input(&self.port, cx)))
                }),
        ));
        fields = fields.child(row(t("Remote folder"), input(&self.directory, cx)));
        if !self.quick {
            fields = fields
                .child(row(t("Tags"), input(&self.tags, cx)))
                .child(row(
                    t("Environment"),
                    check(
                        "production",
                        self.draft.production,
                        if self.draft.production {
                            t("Production")
                        } else {
                            t("Non-production")
                        },
                        cx.listener(|this, _, _, cx| {
                            this.draft.production = !this.draft.production;
                            this.reset_probe(cx)
                        }),
                    ),
                ));
        }
        fields
    }

    fn identity_fields(&self, cx: &Context<Self>) -> Div {
        let mut fields = section();
        let auth = self.draft.auth;
        let mut options = h_flex().min_w_0().flex_1().flex_wrap().gap_1();
        for (kind, name) in [
            (Auth::Automatic, t("Auto")),
            (Auth::Password, t("Password")),
            (Auth::Agent, t("SSH Agent")),
            (Auth::Key, t("Key file")),
            (Auth::Certificate, t("Certificate")),
            (Auth::Alias, t("SSH config")),
        ] {
            options = options.child(
                Button::new(name, name)
                    .label_size(LabelSize::Small)
                    .toggle_state(auth == kind)
                    .selected_style(ButtonStyle::Tinted(TintColor::Accent))
                    .on_click(cx.listener(move |form, _, _, cx| {
                        form.draft.auth = kind;
                        form.reset_probe(cx);
                    })),
            )
        }
        fields = fields.child(row(t("Authentication"), options));
        if matches!(auth, Auth::Key | Auth::Certificate) {
            fields = fields.child(row(t("Private key"), pick(&self.key, "choose-key", cx)))
        }
        if auth == Auth::Certificate {
            fields = fields.child(row(
                t("Certificate"),
                pick(&self.certificate, "choose-cert", cx),
            ))
        }
        if auth == Auth::Password {
            let direct =
                self.via.read(cx).text(cx).trim().is_empty() && self.inherited(cx).is_none();
            let prompt = if !direct && !self.quick {
                t("Only direct password authentication can use the keychain")
            } else if self.draft.remember && !self.quick {
                t("Use saved password when available")
            } else {
                t("Prompt on connection")
            };
            fields = fields.child(row(
                t("Password"),
                Label::new(prompt).size(LabelSize::Small),
            ));
            if direct && !self.quick {
                fields = fields.child(row(
                    t("Keychain"),
                    check(
                        "remember-ssh",
                        self.draft.remember,
                        if cfg!(unix) {
                            t("Remember password after login")
                        } else {
                            t("Remember after SFTP login")
                        },
                        cx.listener(|this, _, _, cx| {
                            this.draft.remember = !this.draft.remember;
                            this.reset_probe(cx)
                        }),
                    ),
                ));
            }
        }
        if auth == Auth::Alias {
            fields = fields.child(row(
                t("SSH config"),
                Button::new("choose-config", t("Import host alias…"))
                    .on_click(cx.listener(|this, _, window, cx| this.import(window, cx))),
            ));
            if !self.aliases.is_empty() {
                let address = self.address.read(cx).text(cx);
                let selected = self
                    .aliases
                    .iter()
                    .find(|alias| alias.name.eq_ignore_ascii_case(address.trim()));
                let aliases = self.aliases.clone();
                let form = cx.weak_entity();
                let saved = self
                    .panel
                    .upgrade()
                    .map(|panel| {
                        panel
                            .read(cx)
                            .registry
                            .read(cx)
                            .catalog
                            .hosts
                            .iter()
                            .filter(|host| host.auth == Auth::Alias)
                            .map(|host| host.address.to_ascii_lowercase())
                            .collect::<std::collections::HashSet<_>>()
                    })
                    .unwrap_or_default();
                let trigger = Button::new(
                    "choose-alias",
                    selected.map_or_else(|| t("Choose a host").to_owned(), aliases::Alias::preview),
                )
                .end_icon(Icon::new(IconName::ChevronDown))
                .truncate(true);
                let picker =
                    PopoverMenu::new("aliases")
                        .trigger(trigger)
                        .menu(move |window, cx| {
                            Some(ContextMenu::build(window, cx, |mut menu, _, _| {
                                for alias in &aliases {
                                    let preview = alias.preview();
                                    let label = if saved.contains(&alias.name.to_ascii_lowercase())
                                    {
                                        format!("{} · {}", preview, t("Saved"))
                                    } else {
                                        preview
                                    };
                                    let name = alias.name.clone();
                                    let form = form.clone();
                                    menu = menu.entry(label, None, move |window, cx| {
                                        form.update(cx, |form, cx| {
                                            form.address.update(cx, |editor, cx| {
                                                editor.set_text(name.clone(), window, cx)
                                            });
                                            form.user
                                                .update(cx, |editor, cx| editor.clear(window, cx));
                                            form.via
                                                .update(cx, |editor, cx| editor.clear(window, cx));
                                            form.reset_probe(cx);
                                        })
                                        .log_err();
                                    });
                                }
                                menu
                            }))
                        });
                let warning =
                    t("Trusted OpenSSH aliases can run local commands and use custom routes.");
                fields = fields.child(row(t("Alias"), picker)).child(row(
                    "",
                    Label::new(warning)
                        .size(LabelSize::Small)
                        .color(Color::Warning),
                ));
            }
        }
        fields
    }

    fn routing_fields(&self, cx: &Context<Self>) -> Div {
        let mut fields = section();
        let hint =
            t("Jump hosts separated by commas, or a SOCKS5 / HTTP proxy URL without credentials.");
        let inherited = self.inherited(cx);
        let overridden = inherited.is_some() && !self.via.read(cx).text(cx).trim().is_empty();
        let source = if overridden {
            t("Route override")
        } else {
            t("Route")
        };
        fields = fields.child(row(source, input(&self.via, cx))).child(row(
            "",
            Label::new(hint).size(LabelSize::Small).color(Color::Muted),
        ));
        if let Some(route) = inherited {
            fields = fields.child(row(
                t("Group route"),
                Label::new(route)
                    .truncate()
                    .when(overridden, |label| label.strikethrough())
                    .color(Color::Muted),
            ));
        }
        fields
    }

    fn forwarding_fields(&self, cx: &Context<Self>) -> Div {
        let mut fields = section();
        let mut choices = h_flex().gap_1();
        for (direction, label) in [
            (Direction::Local, t("Local")),
            (Direction::Remote, t("Remote")),
            (Direction::Dynamic, t("Dynamic")),
        ] {
            choices = choices.child(
                Button::new(label, label)
                    .toggle_state(direction == self.direction)
                    .selected_style(ButtonStyle::Tinted(TintColor::Accent))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.direction = direction;
                        this.reset_probe(cx)
                    })),
            );
        }
        fields = fields.child(row(t("Forwarding"), choices)).child(row(
            t("Listen port"),
            h_flex()
                .flex_1()
                .gap_2()
                .child(Label::new("127.0.0.1"))
                .child(input(&self.listen, cx)),
        ));
        if self.direction != Direction::Dynamic {
            fields = fields.child(row(
                t("Destination"),
                h_flex()
                    .flex_1()
                    .gap_2()
                    .child(input(&self.target, cx))
                    .child(h_flex().w_20().child(input(&self.target_port, cx))),
            ));
        }
        let hint =
            t("Leave the listen port empty to disable. Start the tunnel from the server menu.");
        fields = fields.child(row(
            "",
            Label::new(hint).size(LabelSize::Small).color(Color::Muted),
        ));
        if let Some(panel) = self.panel.upgrade()
            && let Ok(host) = self.collect(cx)
        {
            let panel = panel.read(cx);
            if panel.forward_conflict(&host, cx) {
                fields = fields.child(
                    Label::new(t("This listening port is already used by another tunnel."))
                        .size(LabelSize::Small)
                        .color(Color::Warning),
                );
            } else if let Some(tunnel) = panel.tunnels.get(&host.id) {
                fields = fields.child(row(
                    if tunnel.ready {
                        t("Active")
                    } else {
                        t("Connecting…")
                    },
                    Label::new(tunnel.label.clone()).truncate(),
                ));
            }
        }
        fields
    }

    fn agent_fields(&self, cx: &Context<Self>) -> Div {
        let mut fields = section();
        if let (Some(id), Some(panel)) = (self.original, self.panel.upgrade()) {
            let state = panel.read(cx);
            let enabled = state.diagnostics_enabled(id, cx);
            let current = self.matches_saved(cx);
            fields = fields
                .child(row(t("Host"), Label::new(self.draft.target()).truncate()))
                .child(row(
                    t("Agent permissions"),
                    Label::new(if enabled {
                        t("Project diagnostics enabled")
                    } else {
                        t("Off")
                    })
                    .color(if enabled { Color::Accent } else { Color::Muted }),
                ))
                .when(!current, |view| {
                    view.child(
                        Label::new(t("Save changes before configuring project diagnostics."))
                            .size(LabelSize::Small)
                            .color(Color::Warning),
                    )
                })
                .child(
                    h_flex()
                        .flex_wrap()
                        .gap_2()
                        .child(
                            Button::new(
                                "configure-project-diagnostics",
                                t("Configure project diagnostics…"),
                            )
                            .disabled(!current || self.probe.is_some())
                            .start_icon(Icon::new(IconName::AgentShield).size(IconSize::Small))
                            .on_click(cx.listener(
                                |form, _, window, cx| form.permission_action(false, window, cx),
                            )),
                        )
                        .when(enabled, |row| {
                            row.child(
                                Button::new(
                                    "revoke-project-diagnostics",
                                    t("Revoke project diagnostics"),
                                )
                                .start_icon(
                                    Icon::new(IconName::AgentShieldAlert).size(IconSize::Small),
                                )
                                .on_click(cx.listener(
                                    |form, _, window, cx| form.permission_action(true, window, cx),
                                )),
                            )
                        }),
                );
        } else {
            fields = fields.child(
                Label::new(t("Save the server before configuring project diagnostics."))
                    .size(LabelSize::Small)
                    .color(Color::Muted),
            );
        }
        fields
    }
}

impl Render for ConnectionForm {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if let Some(challenge) = &self.challenge {
            return challenge.clone().into_any_element();
        }
        let fields = match self.page {
            Page::Connection => self.connection_fields(cx),
            Page::Identity => self.identity_fields(cx),
            Page::Routing => self.routing_fields(cx),
            Page::Forwarding => self.forwarding_fields(cx),
            Page::Agent => self.agent_fields(cx),
        };
        let mut tabs = h_flex().gap_1().flex_wrap().flex_none();
        for (page, label) in [
            (Page::Connection, t("Connection")),
            (Page::Identity, t("Identity")),
            (Page::Routing, t("Route")),
            (Page::Forwarding, t("Port forwarding")),
            (Page::Agent, t("Agent permissions")),
        ] {
            if self.quick && matches!(page, Page::Forwarding | Page::Agent) {
                continue;
            }
            tabs = tabs.child(
                Button::new(label, label)
                    .label_size(LabelSize::Small)
                    .toggle_state(page == self.page)
                    .selected_style(ButtonStyle::Tinted(TintColor::Accent))
                    .on_click(cx.listener(move |form, _, window, cx| {
                        form.page = page;
                        form.focus_handle(cx).focus(window, cx);
                        cx.notify()
                    })),
            )
        }
        v_flex()
            .elevation_3(cx)
            .w(px(596.).min(window.viewport_size().width * 0.94))
            .track_focus(&self.focus)
            .max_h(window.viewport_size().height * 0.82)
            .gap_3()
            .p_4()
            .key_context("ServerConnection")
            .on_action(cx.listener(|_, _: &menu::Cancel, _, cx| cx.emit(DismissEvent)))
            .on_action(
                cx.listener(|this, _: &menu::Confirm, window, cx| this.submit(false, window, cx)),
            )
            .child(
                h_flex()
                    .gap_2()
                    .child(Icon::new(IconName::Server).color(Color::Accent))
                    .child(
                        Label::new(if self.quick {
                            t("Quick connect")
                        } else if self.original.is_some() {
                            t("Edit server")
                        } else {
                            t("New server")
                        })
                        .weight(gpui::FontWeight::SEMIBOLD),
                    ),
            )
            .child(tabs)
            .child(
                div()
                    .min_h_0()
                    .max_h((window.viewport_size().height * 0.82 - px(170.)).max(px(100.)))
                    .id("server-fields")
                    .overflow_y_scroll()
                    .child(fields),
            )
            .when(self.probe.is_some() || self.test_result.is_some(), |view| {
                let (message, color) = self.test_result.unwrap_or((t("Connecting…"), Color::Muted));
                let route = self
                    .collect(cx)
                    .ok()
                    .map(|host| {
                        let route = if host.auth == Auth::Alias {
                            t("SSH config").to_owned()
                        } else if !host.via.is_empty() {
                            host.via.clone()
                        } else {
                            self.inherited(cx).unwrap_or_else(|| t("Direct").into())
                        };
                        format!("{} · {}", host.target(), route)
                    })
                    .unwrap_or_default();
                view.child(
                    v_flex()
                        .gap_1()
                        .child(
                            Label::new(route)
                                .size(LabelSize::Small)
                                .color(Color::Muted)
                                .truncate(),
                        )
                        .child(Label::new(message).size(LabelSize::Small).color(color)),
                )
            })
            .when_some(self.error.as_ref(), |view, error| {
                view.child(Label::new(error.clone()).color(Color::Error))
            })
            .child(
                h_flex()
                    .justify_end()
                    .flex_none()
                    .flex_wrap()
                    .gap_2()
                    .child(
                        Button::new(
                            "test-connection",
                            if self.probe.is_some() {
                                t("Cancel connection")
                            } else {
                                t("Test connection")
                            },
                        )
                        .label_size(LabelSize::Small)
                        .start_icon(
                            Icon::new(if self.probe.is_some() {
                                IconName::Stop
                            } else {
                                IconName::SignalHigh
                            })
                            .size(IconSize::Small),
                        )
                        .on_click(cx.listener(|form, _, window, cx| {
                            if form.probe.is_some() {
                                form.reset_probe(cx)
                            } else {
                                form.test_connection(window, cx)
                            }
                        })),
                    )
                    .child(div().flex_1())
                    .child(
                        Button::new("cancel", t("Cancel"))
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(DismissEvent))),
                    )
                    .when(self.quick, |view| {
                        view.child(
                            Button::new("terminal", t("SSH terminal"))
                                .disabled(self.probe.is_some())
                                .on_click(
                                    cx.listener(|this, _, window, cx| {
                                        this.submit(true, window, cx)
                                    }),
                                ),
                        )
                    })
                    .child(
                        Button::new(
                            "save",
                            if self.quick {
                                t("Open files")
                            } else {
                                t("Save")
                            },
                        )
                        .style(ButtonStyle::Tinted(TintColor::Accent))
                        .disabled(self.probe.is_some())
                        .on_click(
                            cx.listener(|this, _, window, cx| this.submit(false, window, cx)),
                        ),
                    ),
            )
            .into_any_element()
    }
}

fn check(
    id: &'static str,
    value: bool,
    label: &'static str,
    listener: impl Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static,
) -> Button {
    Button::new(id, label)
        .start_icon(
            Icon::new(if value {
                IconName::Check
            } else {
                IconName::Dash
            })
            .size(IconSize::Small),
        )
        .toggle_state(value)
        .on_click(listener)
}
