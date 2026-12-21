use super::*;
use gpui::{DismissEvent, PathPromptOptions};
use server_core::host::{Direction, Tunnel, parse_port, valid_host};
use ui::{ContextMenu, PopoverMenu};
use workspace::ModalView;

pub(super) fn field(text: &str, hint: &str, window: &mut Window, cx: &mut App) -> Entity<Editor> {
    cx.new(|cx| {
        let mut editor = Editor::single_line(window, cx);
        editor.set_show_edit_predictions(Some(false), window, cx);
        editor.set_placeholder_text(hint, window, cx);
        if !text.is_empty() {
            editor.set_text(text.to_owned(), window, cx)
        }
        editor
    })
}
pub(super) fn input(editor: &Entity<Editor>, cx: &App) -> impl IntoElement + use<> {
    div()
        .flex_1()
        .min_w_0()
        .px_2()
        .py_1()
        .rounded_md()
        .border_1()
        .border_color(cx.theme().colors().border)
        .bg(cx.theme().colors().editor_background)
        .child(editor.clone())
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

#[derive(PartialEq, Clone, Copy)]
enum Page {
    Connection,
    Routing,
    Forwarding,
}
struct ConnectionForm {
    panel: WeakEntity<ServerPanel>,
    draft: Host,
    original: Option<Uuid>,
    quick: bool,
    page: Page,
    name: Entity<Editor>,
    address: Entity<Editor>,
    port: Entity<Editor>,
    user: Entity<Editor>,
    key: Entity<Editor>,
    certificate: Entity<Editor>,
    group: Entity<Editor>,
    tags: Entity<Editor>,
    directory: Entity<Editor>,
    via: Entity<Editor>,
    listen: Entity<Editor>,
    target: Entity<Editor>,
    target_port: Entity<Editor>,
    direction: Direction,
    aliases: Vec<String>,
    error: Option<String>,
}
pub(super) fn show(
    panel: Entity<ServerPanel>,
    edit: Option<Host>,
    quick: bool,
    window: &mut Window,
    cx: &mut App,
) {
    show_form(panel, edit, quick, false, window, cx)
}
pub(super) fn in_group(
    panel: Entity<ServerPanel>,
    group: String,
    window: &mut Window,
    cx: &mut App,
) {
    show_form(
        panel,
        Some(Host {
            group,
            ..Default::default()
        }),
        false,
        true,
        window,
        cx,
    )
}
pub(super) fn duplicate(
    panel: Entity<ServerPanel>,
    mut host: Host,
    window: &mut Window,
    cx: &mut App,
) {
    host.id = Uuid::new_v4();
    host.revision = Uuid::new_v4();
    host.remember = false;
    host.last_used = 0;
    show_form(panel, Some(host), false, true, window, cx)
}
fn show_form(
    panel: Entity<ServerPanel>,
    edit: Option<Host>,
    quick: bool,
    copy: bool,
    window: &mut Window,
    cx: &mut App,
) {
    window.defer(cx, move |window, cx| {
        // Toolbar and row listeners still hold the panel's update borrow until they return.
        let workspace = panel.read(cx).workspace.clone();
        let panel = panel.downgrade();
        workspace
            .update(cx, |workspace, cx| {
                workspace.toggle_modal(window, cx, |window, cx| {
                    let original = edit.as_ref().filter(|_| !copy).map(|h| h.id);
                    let draft = edit.unwrap_or_default();
                    let tunnel = draft.tunnel.as_ref();
                    let group = field(&draft.group, t("Group name"), window, cx);
                    cx.observe(&group, |_, _, cx| cx.notify()).detach();
                    ConnectionForm {
                        name: field(&draft.name, t("Optional display name"), window, cx),
                        address: field(
                            &draft.address,
                            t("Hostname, IP or SSH command"),
                            window,
                            cx,
                        ),
                        port: field(&draft.port.to_string(), "22", window, cx),
                        user: field(&draft.user, t("Login name"), window, cx),
                        key: field(&draft.key, t("Private key path"), window, cx),
                        certificate: field(
                            &draft.certificate,
                            t("SSH certificate path"),
                            window,
                            cx,
                        ),
                        group,
                        tags: field(&draft.tags, t("Comma-separated tags"), window, cx),
                        directory: field(&draft.directory, t("Login directory"), window, cx),
                        via: field(&draft.via, t("Jump chain or proxy"), window, cx),
                        direction: tunnel.map_or(Direction::Local, |rule| rule.direction),
                        listen: field(
                            &tunnel
                                .map(|rule| rule.listen.to_string())
                                .unwrap_or_default(),
                            t("Off"),
                            window,
                            cx,
                        ),
                        target: field(
                            tunnel.map_or("127.0.0.1", |rule| &rule.target),
                            "127.0.0.1",
                            window,
                            cx,
                        ),
                        target_port: field(
                            &tunnel.map(|rule| rule.port.to_string()).unwrap_or_default(),
                            "5432",
                            window,
                            cx,
                        ),
                        draft,
                        panel,
                        quick,
                        original,
                        aliases: Vec::new(),
                        page: Page::Connection,
                        error: None,
                    }
                })
            })
            .log_err();
    });
}
impl ModalView for ConnectionForm {
    fn fade_out_background(&self) -> bool {
        true
    }
}
impl EventEmitter<DismissEvent> for ConnectionForm {}
impl Focusable for ConnectionForm {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.address.focus_handle(cx)
    }
}
impl ConnectionForm {
    fn populate(&mut self, host: Host, window: &mut Window, cx: &mut Context<Self>) {
        for (field, value) in [
            (&self.address, host.address),
            (&self.user, host.user),
            (&self.key, host.key),
            (&self.via, host.via),
            (&self.port, host.port.to_string()),
        ] {
            field.update(cx, |e, cx| e.set_text(value, window, cx));
        }
        self.draft.auth = host.auth;
        self.draft.remember = false;
        self.error = None;
        cx.notify()
    }
    fn parse(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match Host::parse(self.address.read(cx).text(cx).trim()) {
            Ok(host) => self.populate(host, window, cx),
            Err(error) => {
                self.error = Some(t(&error.to_string()).to_owned());
                cx.notify()
            }
        }
    }
    fn inherited(&self, cx: &App) -> Option<String> {
        let group = self.group.read(cx).text(cx);
        self.panel
            .upgrade()?
            .read(cx)
            .registry
            .read(cx)
            .catalog
            .routes
            .get(group.trim())
            .cloned()
    }
    fn collect(&self, cx: &App) -> Result<Host> {
        let read = |editor: &Entity<Editor>| editor.read(cx).text(cx).trim().to_owned();
        let mut host = self.draft.clone();
        host.name = read(&self.name);
        host.address = read(&self.address);
        host.user = read(&self.user);
        host.port = if host.auth == Auth::Alias {
            22
        } else {
            parse_port(&read(&self.port))?
        };
        host.group = read(&self.group);
        host.tags = read(&self.tags);
        host.via = read(&self.via);
        host.directory = read(&self.directory);
        host.key = if matches!(host.auth, Auth::Key | Auth::Certificate) {
            read(&self.key)
        } else {
            String::new()
        };
        host.certificate = if host.auth == Auth::Certificate {
            read(&self.certificate)
        } else {
            String::new()
        };
        if !host.may_store_password() || self.quick || self.inherited(cx).is_some() {
            host.remember = false
        }
        host.tunnel = if read(&self.listen).is_empty() {
            None
        } else {
            Some(Tunnel {
                direction: self.direction,
                listen: parse_port(&read(&self.listen))?,
                target: read(&self.target),
                port: if self.direction == Direction::Dynamic {
                    0
                } else {
                    parse_port(&read(&self.target_port))?
                },
            })
        };
        host.validate()?;
        Ok(host)
    }
    fn submit(&mut self, terminal: bool, window: &mut Window, cx: &mut Context<Self>) {
        let text = self.address.read(cx).text(cx);
        if text.trim().starts_with("ssh ") || text.contains('@') || text.starts_with("ssh://") {
            self.parse(window, cx);
            return;
        }
        let mut host = match self.collect(cx) {
            Ok(host) => host,
            Err(error) => {
                self.error = Some(t(&error.to_string()).to_owned());
                cx.notify();
                return;
            }
        };
        let Some(panel) = self.panel.upgrade() else {
            return;
        };
        let quick = self.quick;
        let editing = self.original;
        let catalog = &panel.read(cx).registry.read(cx).catalog;
        if let Some(id) = editing {
            let Some(old) = catalog
                .hosts
                .iter()
                .find(|h| h.id == id && h.revision == host.revision && h.group == self.draft.group)
            else {
                self.error = Some(t("This server was edited in another window.").into());
                cx.notify();
                return;
            };
            if catalog.resolved(&host).session_id() != catalog.resolved(old).session_id()
                || host.tunnel != old.tunnel
                || host.remember != old.remember
            {
                host.revision = Uuid::new_v4()
            }
        }
        if !quick && !host.group.is_empty() && !catalog.group_names().contains(&host.group) {
            self.error = Some(t("Group no longer exists").into());
            cx.notify();
            return;
        }
        if !quick && let Err(error) = catalog.resolved(&host).validate() {
            self.error = Some(t(&error.to_string()).to_owned());
            cx.notify();
            return;
        }
        let mut reasons = Vec::new();
        if host.auth == Auth::Alias {
            reasons.push(t(
                "Trusted OpenSSH aliases can run local commands and use custom routes.",
            ));
        }
        if editing.is_some() && self.draft.revision != host.revision {
            reasons.push(t("Changing connection details closes existing sessions and retires the previous saved password."));
        }
        if !reasons.is_empty() {
            let answer = window.prompt(
                PromptLevel::Warning,
                t("Confirm server settings"),
                Some(&format!("{}\n{}", host.target(), reasons.join("\n"))),
                &[t("Cancel"), t("Continue")],
                cx,
            );
            cx.spawn_in(window, async move |this, cx| {
                if answer.await == Ok(1) {
                    this.update_in(cx, |this, window, cx| {
                        this.finish(host, terminal, window, cx)
                    })
                    .log_err();
                }
            })
            .detach();
        } else {
            self.finish(host, terminal, window, cx)
        }
    }
    fn finish(&mut self, host: Host, terminal: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(panel) = self.panel.upgrade() else {
            return;
        };
        let id = host.id;
        if self.quick {
            panel.update(cx, |this, cx| {
                this.connected_only = false;
                this.recent = false;
                this.search
                    .update(cx, |editor, cx| editor.clear(window, cx));
                this.temporary.push(host.clone());
                this.selected = Some(id);
                cx.notify()
            });
            window.defer(cx, move |window, cx| {
                panel.update(cx, |panel, cx| {
                    if terminal {
                        panel.terminal(host, None, false, window, cx)
                    } else {
                        panel.connect(host, true, window, cx)
                    }
                })
            });
        } else {
            let editing = self.original;
            let group = host.group.clone();
            let saved = panel.update(cx, |panel, cx| {
                let registry = panel.registry.clone();
                let result = registry.update(cx, |registry, cx| {
                    if let Some(existing) = editing {
                        ensure!(
                            registry.catalog.hosts.iter().any(|h| h.id == existing
                                && h.revision == self.draft.revision
                                && h.group == self.draft.group),
                            "This server was edited in another window."
                        )
                    }
                    registry.change(
                        |book| {
                            if let Some(item) = book.hosts.iter_mut().find(|h| h.id == id) {
                                *item = host
                            } else {
                                book.hosts.push(host)
                            }
                        },
                        cx,
                    )
                });
                if result.is_ok() {
                    if editing.is_none() {
                        panel.recent = false;
                        panel.connected_only = false;
                        panel
                            .search
                            .update(cx, |editor, cx| editor.clear(window, cx));
                        panel.folded.remove(&group);
                    }
                    panel.selected = Some(id);
                    panel.status = None;
                    cx.notify()
                }
                result
            });
            if let Err(error) = saved {
                self.error = Some(t(&error.to_string()).to_owned());
                cx.notify();
                return;
            }
        }
        cx.emit(DismissEvent)
    }
    fn import(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let choice = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some(t("Choose SSH config").into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            let Some(files) = choice.await?? else {
                return anyhow::Ok(());
            };
            let Some(path) = files.into_iter().next() else {
                return Ok(());
            };
            let aliases = cx
                .background_executor()
                .spawn(async move {
                    use std::io::Read as _;
                    ensure!(
                        path.canonicalize()? == paths::user_ssh_config_file().canonicalize()?,
                        "Select your default OpenSSH config"
                    );
                    let file = std::fs::File::open(path)?;
                    ensure!(file.metadata()?.is_file(), "Select a config file");
                    let mut text = String::new();
                    file.take(1024 * 1024).read_to_string(&mut text)?;
                    let mut names = std::collections::BTreeSet::new();
                    for line in text.lines() {
                        let mut parts = line
                            .split('#')
                            .next()
                            .unwrap_or_default()
                            .split([' ', '\t', '='])
                            .filter(|p| !p.is_empty());
                        if parts
                            .next()
                            .is_some_and(|part| part.eq_ignore_ascii_case("Host"))
                        {
                            names.extend(parts.filter(|name| valid_host(name)).map(str::to_owned));
                        }
                    }
                    anyhow::Ok(names.into_iter().take(256).collect::<Vec<_>>())
                })
                .await;
            this.update(cx, |form, cx| {
                form.aliases = aliases.unwrap_or_default();
                form.error = form.aliases.is_empty().then(|| {
                    t("Select your default OpenSSH config with at least one host alias.").into()
                });
                cx.notify()
            })?;
            Ok(())
        })
        .detach_and_log_err(cx);
    }
}

impl Render for ConnectionForm {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let mut fields = v_flex().gap_2().w_full().min_w_0().flex_none();
        let auth = self.draft.auth;
        match self.page {
            Page::Connection => {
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
                                .on_click(
                                    cx.listener(|form, _, window, cx| form.parse(window, cx)),
                                ),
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
                                form.error = None;
                                cx.notify()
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
                    let direct = self.via.read(cx).text(cx).trim().is_empty()
                        && self.inherited(cx).is_none();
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
                                    cx.notify()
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
                        let editor = self.address.clone();
                        let aliases = self.aliases.clone();
                        fields = fields.child(row(
                            t("Alias"),
                            PopoverMenu::new("aliases")
                                .trigger(
                                    Button::new("choose-alias", t("Choose a host"))
                                        .end_icon(Icon::new(IconName::ChevronDown)),
                                )
                                .menu(move |window, cx| {
                                    let editor = editor.clone();
                                    Some(ContextMenu::build(window, cx, |mut menu, _, _| {
                                        for name in &aliases {
                                            let name = name.clone();
                                            let editor = editor.clone();
                                            menu = menu.entry(
                                                name.clone(),
                                                None,
                                                move |window, cx| {
                                                    editor.update(cx, |editor, cx| {
                                                        editor.set_text(name.clone(), window, cx)
                                                    })
                                                },
                                            );
                                        }
                                        menu
                                    }))
                                }),
                        ));
                    }
                }
                fields = fields.child(row(t("Remote folder"), input(&self.directory, cx)));
            }
            Page::Routing => {
                if !self.quick {
                    fields = fields
                        .child(row(t("Tags"), input(&self.tags, cx)))
                        .child(row(
                            t("Environment"),
                            check(
                                "production",
                                self.draft.production,
                                t("Production"),
                                cx.listener(|this, _, _, cx| {
                                    this.draft.production = !this.draft.production;
                                    cx.notify()
                                }),
                            ),
                        ));
                }
                let hint = t(
                    "Jump hosts separated by commas, or a SOCKS5 / HTTP proxy URL without credentials.",
                );
                fields = fields
                    .child(row(t("Route"), input(&self.via, cx)))
                    .child(row(
                        "",
                        Label::new(hint).size(LabelSize::Small).color(Color::Muted),
                    ));
                if let Some(route) = self.inherited(cx) {
                    fields = fields.child(row(t("Group route"), Label::new(route).truncate()));
                }
            }
            Page::Forwarding => {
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
                                cx.notify()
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
                let hint = t(
                    "Leave the listen port empty to disable. Start the tunnel from the server menu.",
                );
                fields = fields.child(row(
                    "",
                    Label::new(hint).size(LabelSize::Small).color(Color::Muted),
                ));
            }
        }
        let mut tabs = h_flex().gap_1();
        for (page, label) in [
            (Page::Connection, t("Connection")),
            (Page::Routing, t("Group and routing")),
            (Page::Forwarding, t("Port forwarding")),
        ] {
            if self.quick && page == Page::Forwarding {
                continue;
            }
            tabs = tabs.child(
                Button::new(label, label)
                    .toggle_state(page == self.page)
                    .selected_style(ButtonStyle::Tinted(TintColor::Accent))
                    .on_click(cx.listener(move |form, _, _, cx| {
                        form.page = page;
                        cx.notify()
                    })),
            )
        }
        v_flex()
            .elevation_3(cx)
            .w(px(560.))
            .max_w(relative(0.96))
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
            .when_some(self.error.as_ref(), |view, error| {
                view.child(Label::new(error.clone()).color(Color::Error))
            })
            .child(
                h_flex()
                    .justify_end()
                    .gap_2()
                    .child(
                        Button::new("cancel", t("Cancel"))
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(DismissEvent))),
                    )
                    .when(self.quick, |view| {
                        view.child(Button::new("terminal", t("SSH terminal")).on_click(
                            cx.listener(|this, _, window, cx| this.submit(true, window, cx)),
                        ))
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
                        .on_click(
                            cx.listener(|this, _, window, cx| this.submit(false, window, cx)),
                        ),
                    ),
            )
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

#[cfg(test)]
pub(super) async fn test_server_panel(
    cx: &mut gpui::TestAppContext,
) -> (
    Entity<Workspace>,
    Entity<ServerPanel>,
    Entity<Registry>,
    tempfile::TempDir,
    &mut gpui::VisualTestContext,
) {
    cx.executor().allow_parking();
    cx.update(gpui_tokio::init);
    agent_ui::test_support::init_test(cx);
    let temp = tempfile::tempdir().expect("test directory");
    let registry = cx.update(|cx| {
        let queue = cx.new(|cx| Queue::new_at(temp.path().join("history"), cx));
        let registry = cx.new(|_| Registry {
            queue,
            catalog: Catalog::default(),
            loaded: true,
            saving: false,
            error: None,
            right: false,
            generation: 0,
        });
        cx.set_global(Servers(registry.clone()));
        registry
    });
    let project = project::Project::test(fs::FakeFs::new(cx.executor()), [], cx).await;
    let (multi, cx) =
        cx.add_window_view(|window, cx| workspace::MultiWorkspace::test_new(project, window, cx));
    let workspace = multi.read_with(cx, |multi, _| multi.workspace().clone());
    workspace.update_in(cx, |workspace, window, cx| {
        add_to_workspace(workspace, window, cx);
        workspace.focus_panel::<ServerPanel>(window, cx);
    });
    let panel = workspace
        .read_with(cx, |workspace, cx| workspace.panel::<ServerPanel>(cx))
        .expect("server panel");
    cx.run_until_parked();
    (workspace, panel, registry, temp, cx)
}

#[cfg(debug_assertions)]
#[gpui::test]
async fn click_ssh_group_button_opens_modal(cx: &mut gpui::TestAppContext) {
    let (workspace, _panel, registry, _temp, cx) = test_server_panel(cx).await;
    let group = cx.debug_bounds("ICON-FolderAdd").expect("New group button");
    cx.simulate_click(group.center(), gpui::Modifiers::none());
    assert!(workspace.update_in(cx, |workspace, window, cx| {
        workspace.has_active_modal(window, cx)
    }));
    cx.simulate_input("Staging");
    cx.dispatch_action(menu::Confirm);
    cx.run_until_parked();
    assert!(registry.read_with(cx, |registry, _| {
        registry.catalog.groups.contains("Staging")
    }));
    let add = cx.debug_bounds("ICON-Plus").expect("Add to group");
    cx.simulate_click(add.center(), gpui::Modifiers::none());
    let form = workspace
        .read_with(cx, |workspace, cx| {
            workspace.active_modal::<ConnectionForm>(cx)
        })
        .expect("Group server form");
    assert_eq!(
        form.read_with(cx, |form, cx| form.group.read(cx).text(cx)),
        "Staging"
    );
}

#[cfg(debug_assertions)]
#[gpui::test]
async fn click_ssh_server_button_opens_modal(cx: &mut gpui::TestAppContext) {
    let (workspace, _panel, _registry, _temp, cx) = test_server_panel(cx).await;
    let quick = cx
        .debug_bounds("ICON-BoltOutlined")
        .expect("Quick connect")
        .center();
    let group = cx
        .debug_bounds("ICON-FolderAdd")
        .expect("New group")
        .center();
    // The default group's + also matches ICON-Plus. Use the toolbar spacing.
    let new_server = gpui::point(group.x + (group.x - quick.x), group.y);
    for (position, temporary) in [(new_server, false), (quick, true), (new_server, false)] {
        cx.simulate_click(position, gpui::Modifiers::none());
        let form = workspace
            .read_with(cx, |workspace, cx| {
                workspace.active_modal::<ConnectionForm>(cx)
            })
            .expect("Connection form");
        assert_eq!(form.read_with(cx, |form, _| form.quick), temporary);
        cx.dispatch_action(menu::Cancel);
        cx.run_until_parked();
        assert!(!workspace.update_in(cx, |workspace, window, cx| {
            workspace.has_active_modal(window, cx)
        }));
    }
}

#[gpui::test]
async fn creating_servers_respects_the_selected_group_and_search(cx: &mut gpui::TestAppContext) {
    let (workspace, panel, registry, _temp, cx) = test_server_panel(cx).await;
    registry.update(cx, |registry, cx| {
        registry
            .catalog
            .edit_group(None, "Staging", "")
            .expect("create empty group");
        cx.notify();
    });
    for group in ["Staging", ""] {
        cx.update(|window, cx| {
            if group.is_empty() {
                show(panel.clone(), None, false, window, cx);
            } else {
                in_group(panel.clone(), group.to_owned(), window, cx);
            }
        });
        cx.run_until_parked();
        let form = workspace
            .read_with(cx, |workspace, cx| {
                workspace.active_modal::<ConnectionForm>(cx)
            })
            .expect("server form");
        form.update_in(cx, |form, window, cx| {
            assert_eq!(form.group.read(cx).text(cx), group);
            form.populate(
                Host::parse("dev@testing.invalid").expect("server fields"),
                window,
                cx,
            );
            form.submit(false, window, cx);
        });
        cx.run_until_parked();
        registry.read_with(cx, |registry, _| {
            assert_eq!(
                registry
                    .catalog
                    .hosts
                    .last()
                    .map(|host| host.group.as_str()),
                Some(group)
            );
        });
    }
    panel.update_in(cx, |panel, window, cx| {
        panel.folded.insert("Staging".into());
        assert!(panel.is_folded("Staging", cx));
        panel
            .search
            .update(cx, |editor, cx| editor.set_text("testing", window, cx));
        assert!(!panel.is_folded("Staging", cx));
        panel
            .search
            .update(cx, |editor, cx| editor.clear(window, cx));
        assert!(panel.is_folded("Staging", cx));
    });
}
