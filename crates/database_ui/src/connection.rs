use super::*;
use database_core::{Route, TlsMode};
use gpui::{DismissEvent, PathPromptOptions, Subscription};
use ui::{ContextMenu, ContextMenuEntry, PopoverMenu};
use workspace::{DismissDecision, ModalView};

#[derive(Clone, Copy, PartialEq)]
enum Tab {
    General,
    Transport,
    Options,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RedisAuth {
    None,
    Password,
    Acl,
}

fn tls_modes(engine: Engine) -> &'static [TlsMode] {
    match engine {
        Engine::Sqlite => &[],
        Engine::Redis | Engine::Elasticsearch => &[TlsMode::Disabled, TlsMode::VerifyIdentity],
        Engine::Postgres | Engine::Mysql | Engine::Mariadb => &[
            TlsMode::Disabled,
            TlsMode::Preferred,
            TlsMode::Required,
            TlsMode::VerifyCa,
            TlsMode::VerifyIdentity,
        ],
    }
}

fn tls_label(mode: TlsMode) -> &'static str {
    match mode {
        TlsMode::Disabled => t("Disabled · Plain TCP"),
        TlsMode::Preferred => t("Preferred · May use plain TCP"),
        TlsMode::Required => t("Required · No certificate verification"),
        TlsMode::VerifyCa => t("Verify CA · Skip hostname check"),
        TlsMode::VerifyIdentity => t("Verify identity · CA and hostname"),
    }
}

fn tls_risk(mode: TlsMode) -> Option<&'static str> {
    match mode {
        TlsMode::Disabled => Some(t("I accept sending credentials and data in plaintext")),
        TlsMode::Preferred => Some(t("I accept that TLS may fall back to plaintext")),
        TlsMode::Required => Some(t("I accept connecting without certificate verification")),
        TlsMode::VerifyCa => Some(t("I accept skipping hostname verification")),
        TlsMode::VerifyIdentity => None,
    }
}

struct ConnectionDialog {
    panel: Entity<DatabasePanel>,
    focus: FocusHandle,
    _subscription: Subscription,
}

impl ModalView for ConnectionDialog {
    fn on_before_dismiss(&mut self, _: &mut Window, cx: &mut Context<Self>) -> DismissDecision {
        if self.panel.read(cx).saving {
            return DismissDecision::Dismiss(false);
        }
        self.panel.update(cx, |panel, cx| {
            if panel.form.take().is_some() {
                panel.status = None;
            }
            cx.notify();
        });
        DismissDecision::Dismiss(true)
    }
    fn fade_out_background(&self) -> bool {
        true
    }
}

impl EventEmitter<DismissEvent> for ConnectionDialog {}
impl Focusable for ConnectionDialog {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}
impl Render for ConnectionDialog {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.panel.update(cx, |panel, cx| match &panel.form {
            Some(form) => panel.render_form(form, window, cx).into_any_element(),
            None => div().into_any_element(),
        })
    }
}

pub(super) fn icon_path(engine: Engine) -> &'static str {
    match engine {
        Engine::Postgres => "icons/database/postgres.svg",
        Engine::Mysql => "icons/database/mysql.svg",
        Engine::Mariadb => "icons/database/mariadb.svg",
        Engine::Sqlite => "icons/database/sqlite.svg",
        Engine::Redis => "icons/database/redis.svg",
        Engine::Elasticsearch => "icons/database/elastic.svg",
    }
}
pub(super) fn color(engine: Engine, cx: &App) -> Color {
    let (light, dark) = match engine {
        Engine::Postgres => (0x2c649a, 0x6aa9e3),
        Engine::Mysql => (0x007293, 0x50bddd),
        Engine::Mariadb => (0x166458, 0x74ccbc),
        Engine::Sqlite => (0x1765b0, 0x8ac8ff),
        Engine::Redis => (0xbb3031, 0xff7368),
        Engine::Elasticsearch => (0x976300, 0xf1c24e),
    };
    Color::Custom(
        gpui::rgb(if cx.theme().appearance().is_light() {
            light
        } else {
            dark
        })
        .into(),
    )
}
pub(super) fn engine_icon(engine: Engine, cx: &App) -> Icon {
    Icon::from_path(icon_path(engine)).color(color(engine, cx))
}

fn supports_ssh(engine: Engine) -> bool {
    cfg!(any(
        target_os = "linux",
        target_os = "macos",
        target_os = "windows"
    )) && matches!(
        engine,
        Engine::Postgres | Engine::Mysql | Engine::Mariadb | Engine::Redis
    )
}

fn engine_menu(menu: ContextMenu, panel: &Entity<DatabasePanel>, cx: &App) -> ContextMenu {
    let mut menu = menu;
    for (heading, engines) in [
        (
            t("Relational databases"),
            &[
                Engine::Postgres,
                Engine::Mysql,
                Engine::Mariadb,
                Engine::Sqlite,
            ][..],
        ),
        (
            t("Key-value and search"),
            &[Engine::Redis, Engine::Elasticsearch][..],
        ),
    ] {
        menu = menu.header(heading);
        for &engine in engines {
            let panel = panel.clone();
            menu = menu.item(
                ContextMenuEntry::new(engine.label())
                    .custom_icon_path(icon_path(engine))
                    .icon_color(color(engine, cx))
                    .handler(move |window, cx| {
                        panel.update(cx, |panel, cx| panel.create(engine, window, cx));
                    }),
            );
        }
    }
    menu
}

pub(super) fn new_menu(
    panel: Entity<DatabasePanel>,
    window: &mut Window,
    cx: &mut App,
) -> Entity<ContextMenu> {
    ContextMenu::build(window, cx, |menu, _, _| {
        let targets = panel.clone();
        menu.submenu_with_icon(t("Data source"), IconName::Database, move |menu, _, cx| {
            engine_menu(menu, &targets, cx)
        })
        .separator()
        .item(
            ContextMenuEntry::new(t("Open SQLite file…"))
                .icon(IconName::FolderOpen)
                .handler(move |window, cx| {
                    let panel = panel.clone();
                    let prompt = choose_path(t("Choose database file"), cx);
                    window
                        .spawn(cx, async move |cx| {
                            if let Ok(Ok(Some(paths))) = prompt.await
                                && let Some(path) = paths.first()
                            {
                                panel
                                    .update_in(cx, |panel, window, cx| {
                                        panel.create(Engine::Sqlite, window, cx);
                                        if let Some(form) = &panel.form {
                                            form.database.update(cx, |editor, cx| {
                                                editor.set_text(
                                                    path.to_string_lossy().into_owned(),
                                                    window,
                                                    cx,
                                                )
                                            });
                                            if let Some(stem) = path.file_stem() {
                                                form.name.update(cx, |editor, cx| {
                                                    editor.set_text(
                                                        stem.to_string_lossy().into_owned(),
                                                        window,
                                                        cx,
                                                    )
                                                });
                                            }
                                        }
                                    })
                                    .log_err();
                            }
                        })
                        .detach();
                }),
        )
    })
}

fn choose_path(
    prompt: &'static str,
    cx: &mut App,
) -> futures::channel::oneshot::Receiver<anyhow::Result<Option<Vec<std::path::PathBuf>>>> {
    cx.prompt_for_paths(PathPromptOptions {
        files: true,
        directories: false,
        multiple: false,
        prompt: Some(prompt.into()),
    })
}

pub(super) fn empty(panel: Entity<DatabasePanel>, cx: &mut App) -> impl IntoElement {
    let mut list = v_flex().p_3().gap_1p5().child(
        div().pb_1().child(
            Label::new(t("Create a data source"))
                .color(Color::Muted)
                .size(LabelSize::Small),
        ),
    );
    let option = |id: &'static str, icon: Icon, label: SharedString, more: bool| {
        ui::ButtonLike::new(id)
            .aria_label(label.clone())
            .full_width()
            .height(rems(2.).into())
            .tab_index(0_isize)
            .child(
                h_flex()
                    .w_full()
                    .px_1()
                    .gap_2()
                    .child(icon)
                    .child(Label::new(label))
                    .when(more, |row| {
                        row.child(div().flex_1()).child(
                            Icon::new(IconName::ChevronRight)
                                .size(IconSize::Small)
                                .color(Color::Muted),
                        )
                    }),
            )
    };
    let surface = || {
        div()
            .w_full()
            .rounded_sm()
            .bg(cx.theme().colors().editor_background)
    };
    for engine in [Engine::Postgres, Engine::Mysql, Engine::Sqlite] {
        let panel = panel.clone();
        let button = option(
            engine.label(),
            engine_icon(engine, cx),
            engine.label().into(),
            false,
        )
        .on_click(move |_, window, cx| {
            panel.update(cx, |panel, cx| panel.create(engine, window, cx));
        });
        list = list.child(surface().child(button));
    }
    list.child(
        surface().child(
            PopoverMenu::new("all-engines")
                .full_width(true)
                .trigger(option(
                    "all-engine-options",
                    Icon::new(IconName::Ellipsis).color(Color::Muted),
                    t("All data sources").into(),
                    true,
                ))
                .menu(move |window, cx| {
                    Some(ContextMenu::build(window, cx, |menu, _, cx| {
                        engine_menu(menu, &panel, cx)
                    }))
                }),
        ),
    )
}

#[derive(Default)]
struct Protection {
    production: bool,
    read_only: bool,
}

pub(super) struct Form {
    draft: Source,
    inherited: Protection,
    tab: Tab,
    via_ssh: bool,
    cluster: bool,
    redis_auth: RedisAuth,
    confirmed_target: Option<String>,
    ca_cert: Entity<Editor>,
    bastion: Entity<Editor>,
    ssh_user: Entity<Editor>,
    ssh_port: Entity<Editor>,
    peers: Entity<Editor>,
    dirty: bool,
    name: Entity<Editor>,
    host: Entity<Editor>,
    port: Entity<Editor>,
    database: Entity<Editor>,
    user: Entity<Editor>,
    password: Entity<Editor>,
    group: Entity<Editor>,
    _subscriptions: Vec<Subscription>,
    testing: Option<Task<()>>,
    probe: Option<Session>,
}

impl Drop for Form {
    fn drop(&mut self) {
        self.stop_test();
    }
}

fn field(text: &str, masked: bool, window: &mut Window, cx: &mut App) -> Entity<Editor> {
    cx.new(|cx| {
        let mut editor = Editor::single_line(window, cx);
        editor.set_masked(masked, cx);
        editor.set_show_edit_predictions(Some(false), window, cx);
        if !text.is_empty() {
            editor.set_text(text.to_owned(), window, cx);
        }
        editor
    })
}

pub(super) fn input(editor: &Entity<Editor>, cx: &App) -> impl IntoElement {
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

fn file_input(path: &Entity<Editor>, prompt: &'static str, cx: &App) -> impl IntoElement {
    let path = path.clone();
    h_flex()
        .flex_1()
        .min_w_0()
        .gap_1()
        .child(input(&path, cx))
        .child(
            IconButton::new("file", IconName::FolderOpen)
                .aria_label(prompt)
                .tooltip(Tooltip::text(prompt))
                .on_click(move |_, window, cx| {
                    let select = choose_path(prompt, cx);
                    let path = path.clone();
                    window
                        .spawn(cx, async move |cx| {
                            if let Some(paths) = select.await??
                                && let Some(selected) = paths.first()
                            {
                                path.update_in(cx, |editor, window, cx| {
                                    editor.set_text(
                                        selected.to_string_lossy().into_owned(),
                                        window,
                                        cx,
                                    )
                                })?;
                            }
                            anyhow::Ok(())
                        })
                        .detach_and_log_err(cx);
                }),
        )
}

fn labeled(label: &'static str, editor: &Entity<Editor>, cx: &App) -> impl IntoElement {
    row(label, input(editor, cx))
}
fn row(label: &'static str, widget: impl IntoElement) -> impl IntoElement {
    h_flex()
        .w_full()
        .min_w_0()
        .gap_2()
        .child(
            div()
                .w(px(124.))
                .flex_none()
                .child(Label::new(label).color(Color::Muted)),
        )
        .child(widget)
}
impl Form {
    fn stop_test(&mut self) {
        if let Some(session) = self.probe.take() {
            session.close();
        }
        self.testing = None;
    }

    fn show_user(&self) -> bool {
        self.draft.engine != Engine::Redis || self.redis_auth == RedisAuth::Acl
    }

    fn show_password(&self) -> bool {
        match self.draft.engine {
            Engine::Redis => self.redis_auth != RedisAuth::None,
            Engine::Sqlite => false,
            _ => true,
        }
    }

    fn show_ca_cert(&self) -> bool {
        matches!(self.draft.tls, TlsMode::VerifyCa | TlsMode::VerifyIdentity)
    }

    fn source(&self, cx: &App) -> Result<Source> {
        let mut source = self.draft.clone();
        source.name = self.name.read(cx).text(cx).trim().to_string();
        source.database = self.database.read(cx).text(cx).trim().to_string();
        if source.engine == Engine::Redis && (self.cluster || source.database.is_empty()) {
            source.database = "0".into();
        }
        source.ca_cert = if self.show_ca_cert() {
            self.ca_cert.read(cx).text(cx).trim().to_string()
        } else {
            String::new()
        };
        if source.engine == Engine::Sqlite {
            source.user.clear();
            source.host.clear();
            source.port = 0;
            source.tls = TlsMode::Disabled;
        } else {
            source.host = self.host.read(cx).text(cx).trim().to_string();
            source.port = self
                .port
                .read(cx)
                .text(cx)
                .parse()
                .context(t("Invalid port"))?;
            source.user = if self.show_user() {
                self.user.read(cx).text(cx).trim().to_string()
            } else {
                String::new()
            };
        }
        source.route = if self.via_ssh {
            Route::Ssh {
                host: self.bastion.read(cx).text(cx).trim().to_owned(),
                port: self
                    .ssh_port
                    .read(cx)
                    .text(cx)
                    .parse()
                    .context(t("Invalid SSH port"))?,
                user: self.ssh_user.read(cx).text(cx).trim().to_owned(),
            }
        } else if self.cluster {
            Route::Cluster {
                peers: self.peers.read(cx).text(cx).trim().to_string(),
            }
        } else {
            Route::Direct
        };
        if source.name.is_empty() {
            source.name = if source.engine == Engine::Sqlite {
                std::path::Path::new(&source.database)
                    .file_stem()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_default()
            } else {
                format!("{} @ {}", source.engine.label(), source.host)
            };
        }
        Ok(source)
    }

    fn saved(&self, sources: &[Saved], cx: &App) -> Result<(Saved, Option<Zeroizing<String>>)> {
        let source = self.source(cx)?;
        ensure!(
            (!self.inherited.read_only || source.read_only)
                && (!self.inherited.production || source.production),
            "Review account permissions on the General tab"
        );
        let group = self.group.read(cx).text(cx).trim().to_string();
        ensure!(group.len() <= 80 && !group.contains("://"), "Invalid group");
        source.validate()?;
        let key = source.credential_key();
        ensure!(
            !source.requires_transport_confirmation()
                || self.confirmed_target.as_ref() == Some(&key),
            "Confirm the connection risk before testing or saving"
        );
        let password = self
            .show_password()
            .then(|| Zeroizing::new(self.password.read(cx).text(cx)))
            .filter(|password| !password.is_empty());
        let credential = password.is_some()
            || (self.show_password()
                && sources.iter().any(|old| {
                    old.source.id == source.id
                        && old.credential
                        && old.source.credential_key() == key
                }));
        if source.engine == Engine::Redis {
            ensure!(
                self.redis_auth != RedisAuth::Acl || !source.user.is_empty(),
                "Enter a Redis ACL username"
            );
            ensure!(
                self.redis_auth == RedisAuth::None || credential,
                "Enter a Redis password or select No auth"
            );
        }
        Ok((
            Saved {
                source,
                credential,
                group,
            },
            password,
        ))
    }
}

impl DatabasePanel {
    pub(super) fn create(&mut self, engine: Engine, window: &mut Window, cx: &mut Context<Self>) {
        let source = Source {
            id: Uuid::new_v4(),
            name: String::new(),
            engine,
            host: "127.0.0.1".into(),
            port: engine.port(),
            database: String::new(),
            user: String::new(),
            tls: TlsMode::Disabled,
            ca_cert: String::new(),
            read_only: false,
            production: false,
            route: Route::Direct,
        };
        self.edit(
            Some(Saved {
                source,
                credential: false,
                group: String::new(),
            }),
            false,
            window,
            cx,
        );
    }
    pub(super) fn edit(
        &mut self,
        saved: Option<Saved>,
        duplicate: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.form.as_ref().is_some_and(|form| form.dirty) {
            let response = window.prompt(
                PromptLevel::Warning,
                t("Discard changes to this data source?"),
                None,
                &[t("Cancel"), t("Discard")],
                cx,
            );
            cx.spawn_in(window, async move |panel, cx| {
                if response.await == Ok(1) {
                    panel
                        .update_in(cx, |panel, window, cx| {
                            if panel.form.is_some() {
                                panel.show_form(saved, duplicate, window, cx);
                            }
                        })
                        .log_err();
                }
            })
            .detach();
        } else {
            self.show_form(saved, duplicate, window, cx);
        }
    }
    fn show_form(
        &mut self,
        saved: Option<Saved>,
        duplicate: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.loading || self.saving {
            return;
        }
        self.refresh = None;
        self.status = None;
        let mut draft = saved
            .as_ref()
            .map(|saved| saved.source.clone())
            .unwrap_or_else(|| Source {
                route: Default::default(),
                id: Uuid::new_v4(),
                name: String::new(),
                host: "127.0.0.1".into(),
                port: 0,
                engine: Engine::Sqlite,
                user: String::new(),
                database: String::new(),
                read_only: false,
                tls: TlsMode::Disabled,
                ca_cert: String::new(),
                production: false,
            });
        let redis_auth = if !draft.user.is_empty() {
            RedisAuth::Acl
        } else if self
            .sources
            .iter()
            .any(|old| old.source.id == draft.id && !old.credential)
        {
            RedisAuth::None
        } else {
            RedisAuth::Password
        };
        // A duplicate gets an independent credential key but must still inherit the
        // original safeguards until this exact draft is reviewed.
        let inherited = Protection {
            production: draft.production,
            read_only: draft.read_only,
        };
        if duplicate {
            draft.id = Uuid::new_v4();
            draft.name.push_str(" (2)");
        }
        let name = field(&draft.name, false, window, cx);
        name.update(cx, |editor, cx| {
            editor.set_placeholder_text(t("Automatic name"), window, cx)
        });
        let (ssh_host, port_number, ssh_name) = match &draft.route {
            Route::Ssh { host, port, user } => (host.as_str(), *port, user.as_str()),
            _ => ("", 22, ""),
        };
        let bastion = field(ssh_host, false, window, cx);
        let ssh_port = field(&port_number.to_string(), false, window, cx);
        let ssh_user = field(ssh_name, false, window, cx);
        let peers = field(
            if let Route::Cluster { peers } = &draft.route {
                peers
            } else {
                ""
            },
            false,
            window,
            cx,
        );
        peers.update(cx, |editor, cx| {
            editor.set_placeholder_text("host:port, host:port", window, cx)
        });
        let host = field(
            if draft.host.is_empty() {
                "127.0.0.1"
            } else {
                &draft.host
            },
            false,
            window,
            cx,
        );
        let port = field(&draft.port.to_string(), false, window, cx);
        let database = field(&draft.database, false, window, cx);
        let placeholder = match draft.engine {
            Engine::Redis => Some("0"),
            Engine::Postgres => Some(t("Optional · Defaults to username")),
            Engine::Mysql | Engine::Mariadb => Some(t("Optional · Browse databases")),
            _ => None,
        };
        if let Some(placeholder) = placeholder {
            database.update(cx, |editor, cx| {
                editor.set_placeholder_text(placeholder, window, cx)
            });
        }
        let ca_cert = field(&draft.ca_cert, false, window, cx);
        ca_cert.update(cx, |editor, cx| {
            editor.set_placeholder_text(t("System trust store or absolute PEM path"), window, cx)
        });
        let user = field(&draft.user, false, window, cx);
        let password = field("", true, window, cx);
        let group = field(
            saved.as_ref().map(|s| s.group.as_str()).unwrap_or_default(),
            false,
            window,
            cx,
        );
        let subscriptions = [
            &name, &host, &port, &database, &user, &password, &group, &ssh_user, &bastion,
            &ssh_port, &peers, &ca_cert,
        ]
        .into_iter()
        .map(|editor| {
            cx.subscribe(editor, |this, _, event, cx| {
                if matches!(event, EditorEvent::BufferEdited) {
                    this.invalidate(cx);
                }
            })
        })
        .collect();
        let focus = name.focus_handle(cx);
        if self.form.is_none() {
            let panel = cx.entity();
            let workspace = self.workspace.clone();
            window.defer(cx, move |window, cx| {
                workspace
                    .update(cx, |workspace, cx| {
                        workspace.toggle_modal(window, cx, |_, cx| {
                            let subscription = cx.observe(&panel, |_, panel, cx| {
                                if panel.read(cx).form.is_none() {
                                    cx.emit(DismissEvent);
                                } else {
                                    cx.notify();
                                }
                            });
                            ConnectionDialog {
                                panel,
                                focus,
                                _subscription: subscription,
                            }
                        })
                    })
                    .log_err();
            });
        } else {
            focus.focus(window, cx);
        }
        self.form = Some(Form {
            inherited,
            tab: Tab::General,
            via_ssh: matches!(draft.route, Route::Ssh { .. }),
            cluster: matches!(draft.route, Route::Cluster { .. }),
            redis_auth,
            confirmed_target: None,
            ca_cert,
            bastion,
            ssh_port,
            ssh_user,
            peers,
            dirty: false,
            draft,
            name,
            host,
            port,
            database,
            user,
            password,
            group,
            _subscriptions: subscriptions,
            testing: None,
            probe: None,
        });
        cx.notify();
    }

    fn invalidate(&mut self, cx: &mut Context<Self>) {
        if let Some(form) = &mut self.form {
            form.dirty = true;
            form.stop_test();
        }
        self.status = None;
        cx.notify();
    }

    fn cancel_test(&mut self, cx: &mut Context<Self>) {
        if let Some(form) = &mut self.form {
            form.stop_test();
            self.status = Some((t("Connection test canceled").into(), Color::Muted));
            cx.notify();
        }
    }

    pub(super) fn form_key(
        &mut self,
        event: &gpui::KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let modifiers = event.keystroke.modifiers;
        if modifiers.number_of_modifiers() == u8::from(modifiers.shift) {
            let key = match event.keystroke.key.as_str() {
                "tab" if modifiers.shift => "backtab",
                key if !modifiers.shift => key,
                _ => return,
            };
            self.form_command(key, window, cx);
        }
    }

    fn form_command(&mut self, key: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(form) = &self.form else { return };
        if self.saving
            || [
                &form.name,
                &form.host,
                &form.port,
                &form.user,
                &form.password,
                &form.database,
                &form.group,
                &form.bastion,
                &form.ssh_port,
                &form.ssh_user,
                &form.ca_cert,
                &form.peers,
            ]
            .iter()
            .any(|field| field.focus_handle(cx).is_focused(window) && composing(field, cx))
        {
            return;
        }
        match key {
            "escape" if form.testing.is_some() => {
                self.cancel_test(cx);
            }
            "escape" => {
                self.form = None;
                self.status = None;
                self.focus.focus(window, cx);
                cx.notify();
            }
            "tab" | "backtab" => {
                let mut fields = vec![&form.name];
                match form.tab {
                    Tab::General if form.draft.engine == Engine::Sqlite => {
                        fields.push(&form.database)
                    }
                    Tab::General => {
                        fields.extend([&form.host, &form.port]);
                        if form.show_user() {
                            fields.push(&form.user);
                        }
                        if form.show_password() {
                            fields.push(&form.password);
                        }
                        if form.draft.engine != Engine::Redis {
                            fields.push(&form.database);
                        }
                    }
                    Tab::Options => {
                        if form.draft.engine == Engine::Redis && !form.cluster {
                            fields.push(&form.database);
                        }
                        fields.push(&form.group);
                    }
                    Tab::Transport => {
                        if form.show_ca_cert() {
                            fields.push(&form.ca_cert);
                        }
                        if form.via_ssh {
                            fields.extend([&form.bastion, &form.ssh_port, &form.ssh_user]);
                        } else if form.cluster {
                            fields.push(&form.peers);
                        }
                    }
                }
                let Some(index) = fields
                    .iter()
                    .position(|field| field.focus_handle(cx).is_focused(window))
                else {
                    return;
                };
                let next = if key == "backtab" {
                    index + fields.len() - 1
                } else {
                    index + 1
                };
                if let Some(editor) = fields.get(next % fields.len()) {
                    editor.focus_handle(cx).focus(window, cx);
                }
            }
            _ => return,
        }
        cx.stop_propagation();
    }

    fn use_account_permissions(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(form) = &self.form else { return };
        let draft = form.name.entity_id();
        let confirm = window.prompt(
            PromptLevel::Warning,
            t("Remove legacy protection?"),
            Some(t("Saving allows writes within the account’s permissions. Agent access still requires a separate grant.")),
            &[t("Cancel"), t("Use account permissions")],
            cx,
        );
        cx.spawn(async move |panel, cx| {
            if confirm.await == Ok(1) {
                panel
                    .update(cx, |panel, cx| {
                        if let Some(form) = &mut panel.form
                            && form.name.entity_id() == draft
                        {
                            form.inherited = Protection::default();
                            form.draft.read_only = false;
                            form.draft.production = false;
                            panel.invalidate(cx);
                        }
                    })
                    .log_err();
            }
        })
        .detach();
    }

    fn submit(&mut self, test: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.saving {
            return;
        }
        let Some(form) = &self.form else {
            return;
        };
        if form.testing.is_some() {
            return;
        }
        let (saved, password) = match form.saved(&self.sources, cx) {
            Ok(saved) => saved,
            Err(error) => {
                self.error(t(&error.to_string()));
                cx.notify();
                return;
            }
        };
        if test {
            let probe = Session::new(saved.source, Grant::None);
            let task = Self::execute(
                probe.clone(),
                saved.credential,
                password,
                Operation::Test,
                Actor::User,
                false,
                window,
                cx,
            );
            self.status = Some((t("Testing connection…").into(), Color::Muted));
            if let Some(form) = &mut self.form {
                form.probe = Some(probe.clone());
                form.testing = Some(cx.spawn(async move |this, cx| {
                    let result = task.await;
                    this.update(cx, |this, cx| {
                        let Some(form) = &mut this.form else { return };
                        if !form
                            .probe
                            .as_ref()
                            .is_some_and(|session| session.id == probe.id)
                        {
                            return;
                        }
                        form.stop_test();
                        match result {
                            Ok(_) => {
                                this.status =
                                    Some((t("Connection successful").into(), Color::Success))
                            }
                            Err(error) => this.error(t(&error.to_string())),
                        }
                        cx.notify();
                    })
                    .log_err();
                }));
            }
        } else {
            self.persist(saved, false, password, cx);
        }
        cx.notify();
    }

    fn persist(
        &mut self,
        saved: Saved,
        remove: bool,
        password: Option<Zeroizing<String>>,
        cx: &mut Context<Self>,
    ) {
        if self.saving {
            return;
        }
        let id = saved.source.id;
        let mut sources = self.sources.clone();
        let key = saved.source.credential_key();
        let clear_credential = remove || !saved.credential;
        let old = sources
            .iter()
            .find(|s| s.source.id == id && s.credential)
            .map(|s| s.source.credential_key());
        sources.retain(|s| s.source.id != id);
        if !remove {
            if sources.len() >= 256 {
                self.error(t("Too many data sources"));
                return;
            }
            sources.push(saved);
            sources.sort_by(|a, b| (&a.group, &a.source.name).cmp(&(&b.group, &b.source.name)));
        }
        if let Some(form) = self.form.as_mut() {
            form.stop_test();
        }
        self.disconnect(id);
        self.saving = true;
        self.status = None;
        let storage = self.storage_key.clone();
        let store = KeyValueStore::global(cx);
        let provider = credentials(cx);
        cx.spawn(async move |this, cx| {
            let result = async {
                let json = serde_json::to_string(&sources)?;
                if remove {
                    console::history::clear(&store, id, &key, true)
                        .await
                        .map_err(|_| anyhow!(t("Cannot clear query history")))?;
                }
                if let Some(password) = password {
                    provider
                        .write_credentials(&key, "database", password.as_bytes(), cx)
                        .await
                        .map_err(|_| anyhow!(t("Cannot store system credentials")))?;
                }
                store
                    .write_kvp(storage, json)
                    .await
                    .map_err(|_| anyhow!(t("Cannot save data sources")))?;
                let cleanup = if let Some(old) = old
                    && (clear_credential || old != key)
                {
                    provider.delete_credentials(&old, cx).await.is_err()
                } else {
                    false
                };
                anyhow::Ok(cleanup)
            }
            .await;
            this.update(cx, |this, cx| {
                this.saving = false;
                match result {
                    Ok(cleanup) => {
                        this.sources = sources;
                        this.form = None;
                        this.source_filter = None;
                        if cleanup {
                            this.error(t("Remove the old credential from your system keychain"));
                        }
                    }
                    Err(error) => this.error(&error.to_string()),
                }
                cx.notify();
            })
            .log_err();
        })
        .detach();
        cx.notify();
    }

    pub(super) fn remove(&mut self, saved: Saved, window: &mut Window, cx: &mut Context<Self>) {
        let message = format!(
            "{}\n{}",
            connection_target(&saved.source),
            t(
                "Remove the local configuration, query history and saved credential? The database will be kept."
            )
        );
        let prompt = window.prompt(
            PromptLevel::Warning,
            t("Remove data source"),
            Some(&message),
            &[t("Cancel"), t("Remove")],
            cx,
        );
        cx.spawn(async move |this, cx| {
            if prompt.await == Ok(1) {
                this.update(cx, |this, cx| {
                    if this.sources.iter().any(|s| s.source == saved.source) {
                        this.persist(saved, true, None, cx);
                    }
                })
                .log_err();
            }
        })
        .detach();
    }

    fn connection_fields(&self, form: &Form, cx: &mut Context<Self>) -> impl IntoElement {
        let engine = form.draft.engine;
        let mut fields = v_flex().w_full().flex_none().gap_2();
        match form.tab {
            Tab::General => {
                if engine == Engine::Sqlite {
                    fields = fields.child(row(
                        t("Database file"),
                        file_input(&form.database, t("Choose database file"), cx),
                    ));
                } else {
                    fields = fields.child(row(
                        t("Host"),
                        h_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_2()
                            .child(input(&form.host, cx))
                            .child(Label::new(t("Port")).color(Color::Muted))
                            .child(h_flex().w_20().child(input(&form.port, cx))),
                    ));
                    if engine == Engine::Redis {
                        let mut auth = h_flex().flex_wrap().gap_1();
                        for (mode, label) in [
                            (RedisAuth::None, t("No auth")),
                            (RedisAuth::Password, t("Password")),
                            (RedisAuth::Acl, t("ACL")),
                        ] {
                            auth = auth.child(
                                Button::new(label, label)
                                    .toggle_state(form.redis_auth == mode)
                                    .selected_style(ButtonStyle::Tinted(ui::TintColor::Accent))
                                    .on_click(cx.listener(move |panel, _, window, cx| {
                                        if let Some(form) = &mut panel.form
                                            && form.redis_auth != mode
                                        {
                                            form.redis_auth = mode;
                                            form.password
                                                .update(cx, |editor, cx| editor.clear(window, cx));
                                            let focus = match mode {
                                                RedisAuth::Acl => &form.user,
                                                RedisAuth::Password => &form.password,
                                                RedisAuth::None => &form.name,
                                            };
                                            focus.focus_handle(cx).focus(window, cx);
                                            panel.invalidate(cx);
                                        }
                                    })),
                            );
                        }
                        fields = fields.child(row(t("Authentication"), auth));
                    }
                    if form.show_user() {
                        fields = fields.child(labeled(t("Username"), &form.user, cx));
                    }
                    if form.show_password() {
                        fields = fields.child(labeled(
                            if engine == Engine::Elasticsearch
                                && form.user.read(cx).text(cx).is_empty()
                            {
                                t("API key")
                            } else {
                                t("Password")
                            },
                            &form.password,
                            cx,
                        ));
                    }
                    if let Some(saved) = self
                        .sources
                        .iter()
                        .find(|s| s.source.id == form.draft.id && s.credential)
                    {
                        if !form.show_password() {
                            fields = fields.child(row(
                                "",
                                Label::new(t("Saving removes the stored password"))
                                    .color(Color::Warning)
                                    .size(LabelSize::Small),
                            ));
                        } else if form.source(cx).is_ok_and(|source| {
                            source.credential_key() == saved.source.credential_key()
                        }) {
                            fields = fields.child(row(
                                "",
                                Label::new(t(
                                    "Leave blank to reuse credentials for the same target",
                                ))
                                .color(Color::Muted)
                                .size(LabelSize::Small),
                            ));
                        }
                    }
                    if engine != Engine::Redis {
                        fields = fields.child(labeled(
                            if engine == Engine::Elasticsearch {
                                t("Index (optional)")
                            } else {
                                t("Default database")
                            },
                            &form.database,
                            cx,
                        ));
                    }
                }
                if form.inherited.production || form.inherited.read_only {
                    fields = fields.child(row(
                        t("Legacy protection"),
                        Button::new("account-access", t("Use account permissions…")).on_click(
                            cx.listener(|panel, _, window, cx| {
                                panel.use_account_permissions(window, cx);
                            }),
                        ),
                    ));
                }
            }
            Tab::Options => {
                let protected = form.inherited.read_only;
                let production = form.inherited.production;
                if engine == Engine::Redis {
                    fields = if form.cluster {
                        fields.child(row(
                            t("Database number"),
                            Label::new("0").color(Color::Muted),
                        ))
                    } else {
                        fields.child(labeled(t("Database number"), &form.database, cx))
                    };
                }
                fields = fields
                    .child(labeled(t("Group"), &form.group, cx))
                    .child(row(
                        t("Access"),
                        h_flex()
                            .gap_3()
                            .flex_wrap()
                            .child(
                                ui::Checkbox::new("read-only", form.draft.read_only.into())
                                    .label(t("Read-only"))
                                    .disabled(protected)
                                    .tooltip(Tooltip::text(if protected {
                                        t("Review account permissions on the General tab")
                                    } else {
                                        t("Block changes through this connection")
                                    }))
                                    .on_click(cx.listener(|panel, _, _, cx| {
                                        if let Some(form) = &mut panel.form
                                            && !form.inherited.read_only
                                        {
                                            form.draft.read_only = !form.draft.read_only;
                                            panel.invalidate(cx);
                                        }
                                    })),
                            )
                            .child(
                                ui::Checkbox::new("production", form.draft.production.into())
                                    .label(t("Production"))
                                    .disabled(production)
                                    .tooltip(Tooltip::text(if production {
                                        t("Review account permissions on the General tab")
                                    } else {
                                        t("Block changes and Agent access")
                                    }))
                                    .on_click(cx.listener(|panel, _, _, cx| {
                                        if let Some(form) = &mut panel.form
                                            && !form.inherited.production
                                        {
                                            form.draft.production = !form.draft.production;
                                            panel.invalidate(cx);
                                        }
                                    })),
                            ),
                    ))
                    .child(row(
                        t("Agent"),
                        Label::new(if form.draft.production {
                            t("Disabled in production")
                        } else {
                            t("Requires a separate session grant")
                        })
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                    ))
                    .child(row(
                        t("Driver"),
                        h_flex()
                            .gap_2()
                            .child(engine_icon(engine, cx))
                            .child(Label::new(engine.label())),
                    ))
                    .child(row(t("Scope"), Label::new(t("Current workspace"))));
            }
            Tab::Transport => {
                let panel = cx.entity();
                let selected = form.draft.tls;
                fields = fields.child(row(
                    t("TLS mode"),
                    PopoverMenu::new("tls-mode")
                        .trigger(
                            Button::new("tls", tls_label(selected))
                                .style(ButtonStyle::Outlined)
                                .end_icon(Icon::new(IconName::ChevronDown).size(IconSize::Small))
                                .disabled(form.via_ssh),
                        )
                        .menu(move |window, cx| {
                            Some(ContextMenu::build(window, cx, |mut menu, _, _| {
                                for &mode in tls_modes(engine) {
                                    let panel = panel.clone();
                                    menu = menu.toggleable_entry(
                                        tls_label(mode),
                                        mode == selected,
                                        IconPosition::Start,
                                        None,
                                        move |_, cx| {
                                            panel.update(cx, |panel, cx| {
                                                if let Some(form) = &mut panel.form
                                                    && !form.via_ssh
                                                    && form.draft.tls != mode
                                                {
                                                    form.draft.tls = mode;
                                                    form.confirmed_target = None;
                                                    panel.invalidate(cx);
                                                }
                                            });
                                        },
                                    );
                                }
                                menu
                            }))
                        }),
                ));
                if form.show_ca_cert() {
                    fields = fields.child(row(
                        t("CA certificate"),
                        file_input(&form.ca_cert, t("Choose CA certificate"), cx),
                    ));
                }
                if supports_ssh(engine) {
                    let toggle = ui::Checkbox::new("ssh", form.via_ssh.into())
                        .label(t("Use SSH agent"))
                        .disabled(form.cluster || form.draft.tls != TlsMode::Disabled)
                        .tooltip(Tooltip::text(t("Requires a trusted host key and a database on the SSH server’s loopback interface.")))
                        .on_click(cx.listener(|panel, _, _, cx| {
                            if let Some(form) = &mut panel.form {
                                form.via_ssh = !form.via_ssh;
                                panel.invalidate(cx);
                            }
                        }));
                    fields = fields.child(row(t("SSH tunnel"), toggle));
                }
                if form.via_ssh {
                    fields = fields
                        .child(row(
                            t("SSH host"),
                            h_flex()
                                .flex_1()
                                .min_w_0()
                                .gap_2()
                                .child(input(&form.bastion, cx))
                                .child(Label::new(t("Port")).color(Color::Muted))
                                .child(h_flex().w_20().child(input(&form.ssh_port, cx))),
                        ))
                        .child(labeled(t("SSH user"), &form.ssh_user, cx));
                }
                if engine == Engine::Redis {
                    fields = fields.child(row(
                        t("Cluster"),
                        ui::Checkbox::new("cluster", form.cluster.into())
                            .label(t("Redis Cluster"))
                            .disabled(form.via_ssh)
                            .on_click(cx.listener(|panel, _, _, cx| {
                                if let Some(form) = &mut panel.form {
                                    form.cluster = !form.cluster;
                                    panel.invalidate(cx);
                                }
                            })),
                    ));
                    if form.cluster {
                        fields = fields.child(labeled(t("Other primaries"), &form.peers, cx));
                    }
                }
            }
        }
        fields
    }

    fn render_form(
        &self,
        form: &Form,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let size = window.viewport_size();
        let width = (size.width - px(52.)).clamp(px(360.), px(850.));
        let engine = form.draft.engine;
        let max_height = match (engine, form.tab) {
            (Engine::Sqlite, Tab::General) if !form.draft.production && !form.draft.read_only => {
                px(292.)
            }
            (Engine::Sqlite, _) => px(364.),
            _ => px(508.),
        };
        let height = (size.height - px(176.)).clamp(px(270.), max_height);
        let panel = cx.entity();
        let mut left = v_flex()
            .flex_none()
            .w(px(208.))
            .h_full()
            .border_r_1()
            .border_color(cx.theme().colors().border)
            .bg(cx.theme().colors().panel_background)
            .child(
                h_flex()
                    .justify_between()
                    .px_3()
                    .h_10()
                    .child(Label::new(t("Data sources")).weight(gpui::FontWeight::MEDIUM))
                    .child(
                        PopoverMenu::new("add-to-list")
                            .trigger_with_tooltip(
                                IconButton::new("new", IconName::Plus)
                                    .aria_label(t("New data source")),
                                Tooltip::text(t("New data source")),
                            )
                            .menu(move |window, cx| {
                                Some(ContextMenu::build(window, cx, |menu, _, cx| {
                                    engine_menu(menu, &panel, cx)
                                }))
                            }),
                    ),
            );
        let mut items = v_flex()
            .id("profile-list")
            .flex_1()
            .min_h_0()
            .p_1()
            .overflow_y_scroll();
        let current = form.name.read(cx).text(cx);
        let caption = if current.is_empty() {
            engine.label().to_owned()
        } else {
            current
        };
        let mut found = false;
        for (index, saved) in self.sources.iter().enumerate() {
            let selected = saved.source.id == form.draft.id;
            found |= selected;
            let saved = saved.clone();
            items = items.child(
                h_flex()
                    .id(("profile", index))
                    .w_full()
                    .h_8()
                    .rounded_md()
                    .px_2()
                    .gap_2()
                    .cursor_pointer()
                    .when(selected, |row| row.bg(cx.theme().colors().element_selected))
                    .hover(|row| row.bg(cx.theme().colors().element_hover))
                    .child(engine_icon(saved.source.engine, cx).size(IconSize::Small))
                    .child(
                        Label::new(if selected {
                            caption.clone()
                        } else {
                            saved.source.name.clone()
                        })
                        .truncate()
                        .flex_1(),
                    )
                    .on_click(cx.listener(move |panel, _, window, cx| {
                        if !selected {
                            panel.edit(Some(saved.clone()), false, window, cx);
                        }
                    })),
            );
        }
        if !found {
            items = items.child(
                h_flex()
                    .h_8()
                    .gap_2()
                    .px_2()
                    .rounded_md()
                    .bg(cx.theme().colors().element_selected)
                    .child(engine_icon(engine, cx).size(IconSize::Small))
                    .child(Label::new(caption).truncate().flex_1())
                    .child(
                        Label::new(t("New"))
                            .color(Color::Accent)
                            .size(LabelSize::XSmall),
                    ),
            );
        }
        left = left.child(items);
        let mut tabs = h_flex()
            .gap_1()
            .border_b_1()
            .border_color(cx.theme().colors().border)
            .pb_2();
        for (tab, label) in [
            (Tab::General, t("General")),
            (
                Tab::Transport,
                if supports_ssh(engine) {
                    "SSH / TLS"
                } else {
                    t("Security")
                },
            ),
            (
                Tab::Options,
                if engine == Engine::Redis {
                    t("Advanced")
                } else {
                    t("Options")
                },
            ),
        ] {
            if engine == Engine::Sqlite && tab == Tab::Transport {
                continue;
            }
            tabs = tabs.child(
                Button::new(label, label)
                    .toggle_state(form.tab == tab)
                    .selected_style(ButtonStyle::Tinted(ui::TintColor::Accent))
                    .on_click(cx.listener(move |panel, _, window, cx| {
                        if let Some(form) = &mut panel.form {
                            form.tab = tab;
                            form.name.focus_handle(cx).focus(window, cx);
                            cx.notify();
                        }
                    })),
            );
        }
        let change_engine = cx.entity();
        let mut right = v_flex()
            .flex_1()
            .min_w_0()
            .h_full()
            .px_4()
            .pt_3()
            .gap_2()
            .child(
                h_flex()
                    .w_full()
                    .gap_2()
                    .when(!found, |header| {
                        header.child(
                            PopoverMenu::new("switch-engine")
                                .trigger(
                                    Button::new("engine", engine.label())
                                        .start_icon(engine_icon(engine, cx))
                                        .end_icon(
                                            Icon::new(IconName::ChevronDown).size(IconSize::Small),
                                        ),
                                )
                                .menu(move |window, cx| {
                                    Some(ContextMenu::build(window, cx, |menu, _, cx| {
                                        engine_menu(menu, &change_engine, cx)
                                    }))
                                }),
                        )
                    })
                    .when(found, |header| {
                        header
                            .child(engine_icon(engine, cx))
                            .child(Label::new(engine.label()).weight(gpui::FontWeight::SEMIBOLD))
                    })
                    .child(div().flex_1())
                    .when(form.draft.production, |row| {
                        row.child(
                            Label::new(t("Production"))
                                .color(Color::Warning)
                                .size(LabelSize::Small),
                        )
                    })
                    .when(form.draft.read_only, |row| {
                        row.child(
                            Label::new(t("Read-only"))
                                .color(Color::Muted)
                                .size(LabelSize::Small),
                        )
                    })
                    .child(
                        IconButton::new("close", IconName::Close)
                            .aria_label(t("Cancel"))
                            .disabled(self.saving)
                            .tooltip(Tooltip::text(t("Cancel")))
                            .on_click(cx.listener(|panel, _, _, cx| {
                                panel.form = None;
                                panel.status = None;
                                cx.notify();
                            })),
                    ),
            )
            .child(labeled(t("Name"), &form.name, cx))
            .child(tabs)
            .child(
                v_flex()
                    .id("connection-options")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .child(self.connection_fields(form, cx)),
            );
        let mut blocked = false;
        if let Ok(source) = form.source(cx)
            && !source.host.is_empty()
            && source.requires_transport_confirmation()
            && let Some(risk) = tls_risk(source.tls)
        {
            let key = source.credential_key();
            let confirmed = form.confirmed_target.as_ref() == Some(&key);
            blocked = !confirmed || engine == Engine::Elasticsearch;
            let warning = h_flex()
                .w_full()
                .flex_none()
                .px_2()
                .py_1()
                .gap_2()
                .rounded_md()
                .bg(cx.theme().status().warning_background.opacity(0.5))
                .child(
                    Icon::new(IconName::Warning)
                        .size(IconSize::Small)
                        .color(Color::Warning),
                );
            right = right.child(if engine == Engine::Elasticsearch {
                warning.child(
                    Label::new(t("Remote connections require verified TLS")).color(Color::Warning),
                )
            } else {
                warning.child(
                    ui::Checkbox::new("accept-transport-risk", confirmed.into())
                        .label(risk)
                        .label_size(LabelSize::Small)
                        .label_color(Color::Warning)
                        .on_click(cx.listener(move |panel, _, _, cx| {
                            if let Some(form) = &mut panel.form {
                                form.confirmed_target = (!confirmed).then(|| key.clone());
                                panel.invalidate(cx);
                            }
                        })),
                )
            });
        }
        if let Some((message, color)) = &self.status {
            right = right.child(
                h_flex()
                    .w_full()
                    .gap_1()
                    .when(form.testing.is_some(), |row| {
                        row.child(ui::SpinnerLabel::new())
                    })
                    .child(
                        Label::new(message.clone())
                            .size(LabelSize::Small)
                            .color(*color)
                            .single_line()
                            .truncate()
                            .flex_1(),
                    )
                    .child(
                        IconButton::new("copy-connection-status", IconName::Copy)
                            .icon_size(IconSize::Small)
                            .aria_label(t("Copy status"))
                            .tooltip(Tooltip::text(t("Copy status")))
                            .on_click({
                                let message = message.clone();
                                move |_, _, cx| {
                                    cx.write_to_clipboard(gpui::ClipboardItem::new_string(
                                        message.clone(),
                                    ))
                                }
                            }),
                    )
                    .id("connection-status")
                    .tooltip(Tooltip::text(message.clone())),
            );
        }
        right = right.child(
            h_flex()
                .w_full()
                .flex_none()
                .border_t_1()
                .border_color(cx.theme().colors().border)
                .py_3()
                .gap_2()
                .when(form.testing.is_some(), |row| {
                    row.child(
                        Button::new("stop-test", t("Stop test"))
                            .start_icon(Icon::new(IconName::Stop).size(IconSize::Small))
                            .on_click(cx.listener(|panel, _, _, cx| panel.cancel_test(cx))),
                    )
                })
                .when(form.testing.is_none(), |row| {
                    row.child(
                        Button::new("test", t("Test connection"))
                            .color(Color::Accent)
                            .tooltip(Tooltip::for_action_title(
                                t("Test connection"),
                                &TestConnection,
                            ))
                            .start_icon(Icon::new(IconName::BoltOutlined).size(IconSize::Small))
                            .disabled(blocked || form.testing.is_some() || self.saving)
                            .on_click(
                                cx.listener(|panel, _, window, cx| panel.submit(true, window, cx)),
                            ),
                    )
                })
                .child(div().flex_1())
                .child(
                    Button::new("cancel", t("Cancel"))
                        .style(ButtonStyle::Outlined)
                        .disabled(self.saving)
                        .on_click(cx.listener(|panel, _, _, cx| {
                            panel.form = None;
                            panel.status = None;
                            cx.notify();
                        })),
                )
                .child(
                    Button::new("save", t("Save"))
                        .style(ButtonStyle::Tinted(ui::TintColor::Accent))
                        .tooltip(Tooltip::for_action_title(t("Save"), &SaveConnection))
                        .disabled(blocked || self.saving || form.testing.is_some())
                        .on_click(
                            cx.listener(|panel, _, window, cx| panel.submit(false, window, cx)),
                        ),
                ),
        );
        h_flex()
            .key_context("DatabaseConnection")
            .capture_action(
                cx.listener(|panel, _: &editor::actions::Cancel, window, cx| {
                    panel.form_command("escape", window, cx)
                }),
            )
            .capture_action(cx.listener(|panel, _: &editor::actions::Tab, window, cx| {
                panel.form_command("tab", window, cx)
            }))
            .capture_action(
                cx.listener(|panel, _: &editor::actions::Backtab, window, cx| {
                    panel.form_command("backtab", window, cx)
                }),
            )
            .capture_action(cx.listener(|panel, _: &menu::Cancel, window, cx| {
                panel.form_command("escape", window, cx)
            }))
            .capture_action(cx.listener(|panel, _: &menu::SelectNext, window, cx| {
                panel.form_command("tab", window, cx)
            }))
            .capture_action(cx.listener(|panel, _: &menu::SelectPrevious, window, cx| {
                panel.form_command("backtab", window, cx)
            }))
            .on_action(
                cx.listener(|panel, _: &TestConnection, window, cx| panel.submit(true, window, cx)),
            )
            .on_action(
                cx.listener(|panel, _: &SaveConnection, window, cx| {
                    panel.submit(false, window, cx)
                }),
            )
            .w(width)
            .h(height)
            .elevation_2(cx)
            .overflow_hidden()
            .capture_key_down(
                cx.listener(|panel, event, window, cx| panel.form_key(event, window, cx)),
            )
            .when(width > px(690.), |dialog| dialog.child(left))
            .child(right)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use gpui::TestAppContext;
    use settings::SettingsStore;

    #[test]
    fn transport_choices_follow_driver_capabilities() {
        assert!(tls_modes(Engine::Sqlite).is_empty());
        for engine in [Engine::Elasticsearch, Engine::Redis] {
            assert_eq!(
                tls_modes(engine),
                &[TlsMode::Disabled, TlsMode::VerifyIdentity]
            );
        }
        for engine in [Engine::Mysql, Engine::Mariadb, Engine::Postgres] {
            assert_eq!(tls_modes(engine).len(), 5);
            for &mode in tls_modes(engine) {
                assert_eq!(tls_risk(mode).is_some(), mode != TlsMode::VerifyIdentity);
            }
        }
    }

    pub(crate) async fn setup(
        cx: &mut TestAppContext,
    ) -> (
        Entity<Workspace>,
        Entity<DatabasePanel>,
        &mut gpui::VisualTestContext,
    ) {
        cx.update(|cx| {
            let settings = SettingsStore::test(cx);
            cx.set_global(settings);
            cx.set_global(db::AppDatabase::test_new());
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            editor::init(cx);
        });
        let project = project::Project::test(fs::FakeFs::new(cx.executor()), [], cx).await;
        let (multi, cx) = cx
            .add_window_view(|window, cx| workspace::MultiWorkspace::test_new(project, window, cx));
        let workspace = multi.read_with(cx, |multi, _| multi.workspace().clone());
        workspace.update_in(cx, add_to_workspace);
        cx.run_until_parked();
        let panel = workspace
            .read_with(cx, |workspace, cx| workspace.panel::<DatabasePanel>(cx))
            .expect("database panel");
        (workspace, panel, cx)
    }

    #[gpui::test]
    async fn sql_database_is_optional_and_transport_consent_is_target_specific(
        cx: &mut TestAppContext,
    ) {
        let (workspace, panel, cx) = setup(cx).await;
        for engine in [Engine::Mysql, Engine::Mariadb, Engine::Postgres] {
            panel.update_in(cx, |panel, window, cx| {
                panel.create(engine, window, cx);
                let form = panel.form.as_mut().expect("SQL form");
                form.user
                    .update(cx, |editor, cx| editor.set_text("reader", window, cx));
                let (saved, _) = form.saved(&[], cx).expect("optional default database");
                assert!(saved.source.database.is_empty());
                assert_eq!(saved.source.tls, TlsMode::Disabled);
                form.host
                    .update(cx, |editor, cx| editor.set_text("db.example", window, cx));
                for mode in [
                    TlsMode::Disabled,
                    TlsMode::Preferred,
                    TlsMode::Required,
                    TlsMode::VerifyCa,
                ] {
                    form.draft.tls = mode;
                    assert!(form.saved(&[], cx).is_err());
                    form.confirmed_target = Some(form.source(cx).expect("target").credential_key());
                    assert!(form.saved(&[], cx).is_ok());
                }
                form.port
                    .update(cx, |editor, cx| editor.set_text("1234", window, cx));
                assert!(form.saved(&[], cx).is_err());
                form.draft.tls = TlsMode::VerifyIdentity;
                assert!(form.saved(&[], cx).is_ok());
                form.ca_cert
                    .update(cx, |editor, cx| editor.set_text("relative.pem", window, cx));
                assert!(form.saved(&[], cx).is_err());
                form.draft.tls = TlsMode::Disabled;
                assert!(
                    form.source(cx)
                        .expect("plain connection")
                        .ca_cert
                        .is_empty()
                );
                form.tab = Tab::Transport;
            });
            cx.run_until_parked();
            workspace.update_in(cx, |workspace, window, cx| workspace.hide_modal(window, cx));
            cx.run_until_parked();
        }
    }

    #[gpui::test]
    async fn redis_authentication_controls_hidden_fields_and_credential_cleanup(
        cx: &mut TestAppContext,
    ) {
        let keychain = std::sync::Arc::new(
            credentials_provider::test_support::FakeCredentialsProvider::default(),
        );
        cx.update(|cx| {
            cx.set_global(zed_credentials_provider::ZedCredentialsProvider(
                keychain.clone(),
            ))
        });
        let (_workspace, panel, cx) = setup(cx).await;
        panel.update_in(cx, |panel, window, cx| {
            panel.create(Engine::Redis, window, cx);
            let form = panel.form.as_mut().expect("Redis form");
            assert_eq!(form.redis_auth, RedisAuth::Password);
            assert!(form.database.read(cx).text(cx).is_empty());
            assert!(form.saved(&[], cx).is_err());
            form.password
                .update(cx, |editor, cx| editor.set_text("fixture", window, cx));
            let (saved, _) = form.saved(&[], cx).expect("password only");
            assert_eq!(saved.source.database, "0");
            assert!(saved.source.user.is_empty() && saved.credential);
            form.redis_auth = RedisAuth::Acl;
            assert!(form.saved(&[], cx).is_err());
            form.user
                .update(cx, |editor, cx| editor.set_text("reader", window, cx));
            form.database
                .update(cx, |editor, cx| editor.set_text("7", window, cx));
            let (acl, _) = form.saved(&[], cx).expect("ACL");
            assert_eq!(acl.source.user, "reader");
            assert_eq!(acl.source.database, "7");
            form.cluster = true;
            form.peers.update(cx, |editor, cx| {
                editor.set_text("127.0.0.1:6380", window, cx)
            });
            assert_eq!(form.saved(&[], cx).expect("cluster").0.source.database, "0");
            keychain
                .state
                .lock()
                .keys
                .insert(saved.source.credential_key(), vec![1]);
            panel.sources.push(saved.clone());
            panel.show_form(Some(saved), false, window, cx);
            let form = panel.form.as_mut().expect("edited source");
            assert!(form.saved(&panel.sources, cx).expect("reuse").0.credential);
            form.password
                .update(cx, |editor, cx| editor.set_text("fixture", window, cx));
            form.redis_auth = RedisAuth::None;
            let (anonymous, password) = form.saved(&panel.sources, cx).expect("anonymous");
            assert!(
                !anonymous.credential && password.is_none() && anonymous.source.user.is_empty()
            );
            panel.submit(false, window, cx);
        });
        cx.run_until_parked();
        panel.update_in(cx, |panel, window, cx| {
            assert!(panel.form.is_none());
            let saved = panel.sources.first().expect("saved source").clone();
            assert!(!saved.credential);
            panel.edit(Some(saved), false, window, cx);
            let form = panel.form.as_ref().expect("anonymous source");
            assert_eq!(form.redis_auth, RedisAuth::None);
            assert!(!form.show_user() && !form.show_password());
        });
        assert!(keychain.state.lock().keys.is_empty());
        keychain.assert_reads(&[]);
    }

    #[gpui::test]
    async fn legacy_protection_requires_confirmation_and_save(cx: &mut TestAppContext) {
        let (_workspace, panel, cx) = setup(cx).await;
        panel.update_in(cx, |panel, window, cx| {
            panel.create(Engine::Mysql, window, cx);
            let form = panel.form.as_mut().expect("draft");
            form.draft.production = true;
            form.draft.read_only = true;
            panel.sources.push(Saved {
                source: form.draft.clone(),
                credential: false,
                group: String::new(),
            });
            panel.use_account_permissions(window, cx);
        });
        cx.simulate_prompt_answer("Cancel");
        cx.run_until_parked();
        panel.update_in(cx, |panel, window, cx| {
            let draft = &panel.form.as_ref().expect("draft").draft;
            assert!(draft.production && draft.read_only);
            panel.use_account_permissions(window, cx);
        });
        cx.simulate_prompt_answer("Use account permissions");
        cx.run_until_parked();
        panel.read_with(cx, |panel, _| {
            let draft = &panel.form.as_ref().expect("draft").draft;
            assert!(!draft.production && !draft.read_only);
            assert!(panel.sources.first().expect("saved").source.production);
        });
    }

    #[gpui::test]
    async fn search_duplicate_preserves_protection_until_confirmed(cx: &mut TestAppContext) {
        let (_workspace, panel, cx) = setup(cx).await;
        panel.update_in(cx, |panel, window, cx| {
            panel.create(Engine::Mysql, window, cx);
            let mut source = panel.form.as_ref().expect("initial").draft.clone();
            source.name = "protected".into();
            source.user = "reader".into();
            source.production = true;
            source.read_only = true;
            let saved = Saved {
                source,
                credential: true,
                group: String::new(),
            };
            panel.sources.push(saved.clone());
            panel.show_form(Some(saved.clone()), true, window, cx);
            let copy = panel.form.as_mut().expect("duplicate");
            assert_ne!(copy.draft.id, saved.source.id);
            let (duplicate, secret) = copy.saved(&panel.sources, cx).expect("protected copy");
            assert!(duplicate.source.production && duplicate.source.read_only);
            assert!(!duplicate.credential && secret.is_none());
            for (production, read_only) in [(false, true), (true, false), (false, false)] {
                copy.draft.production = production;
                copy.draft.read_only = read_only;
                assert!(
                    copy.saved(&panel.sources, cx).is_err(),
                    "a copy must retain protection until reviewed"
                );
            }
            copy.draft.production = true;
            copy.draft.read_only = true;
            panel.use_account_permissions(window, cx);
        });
        cx.simulate_prompt_answer("Cancel");
        cx.run_until_parked();
        panel.update_in(cx, |panel, window, cx| {
            let form = panel.form.as_ref().expect("copy");
            assert!(form.draft.production && form.draft.read_only);
            panel.use_account_permissions(window, cx);
        });
        cx.simulate_prompt_answer("Use account permissions");
        cx.run_until_parked();
        panel.read_with(cx, |panel, cx| {
            let form = panel.form.as_ref().expect("copy");
            let (saved, _) = form.saved(&panel.sources, cx).expect("reviewed copy");
            assert!(!saved.source.production && !saved.source.read_only);
            let original = panel.sources.first().expect("original");
            assert!(original.source.production && original.source.read_only);
        });
    }

    #[gpui::test]
    async fn search_connection_dialog_escape_cancels_test_before_dismissal(
        cx: &mut TestAppContext,
    ) {
        let (_workspace, panel, cx) = setup(cx).await;
        cx.cx.update(|cx| {
            cx.bind_keys([
                gpui::KeyBinding::new("escape", editor::actions::Cancel, Some("Editor")),
                gpui::KeyBinding::new("tab", editor::actions::Tab, Some("Editor")),
                gpui::KeyBinding::new("shift-tab", editor::actions::Backtab, Some("Editor")),
            ])
        });
        panel.update_in(cx, |panel, window, cx| {
            panel.create(Engine::Sqlite, window, cx)
        });
        cx.run_until_parked();
        cx.simulate_keystrokes("tab");
        cx.run_until_parked();
        panel.update_in(cx, |panel, window, cx| {
            assert!(
                panel
                    .form
                    .as_ref()
                    .expect("draft")
                    .database
                    .focus_handle(cx)
                    .is_focused(window)
            )
        });
        cx.simulate_keystrokes("shift-tab");
        cx.run_until_parked();
        panel.update_in(cx, |panel, window, cx| {
            panel
                .form
                .as_ref()
                .expect("dialog")
                .name
                .update(cx, |editor, cx| {
                    editor.set_text("unsaved", window, cx);
                });
        });
        cx.run_until_parked();
        panel.update(cx, |panel, cx| {
            panel.form.as_mut().expect("dialog").testing =
                Some(cx.spawn(async |_, _| futures::future::pending().await));
        });
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        panel.read_with(cx, |panel, cx| {
            let form = panel.form.as_ref().expect("keep the dialog open");
            assert!(form.testing.is_none());
            assert_eq!(form.name.read(cx).text(cx), "unsaved");
        });
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        assert!(panel.read_with(cx, |panel, _| panel.form.is_none()));
    }

    #[gpui::test]
    async fn source_editor_is_a_workspace_modal_and_cancel_discards_fields(
        cx: &mut TestAppContext,
    ) {
        let (workspace, panel, cx) = setup(cx).await;
        for engine in Engine::ALL {
            panel.update_in(cx, |panel, window, cx| panel.create(engine, window, cx));
            cx.run_until_parked();
            assert!(workspace.read_with(cx, |workspace, cx| {
                workspace.active_modal::<ConnectionDialog>(cx).is_some()
            }));
            panel.read_with(cx, |panel, cx| {
                let form = panel.form.as_ref().expect("draft");
                assert_eq!(form.draft.engine, engine);
                assert_eq!(form.port.read(cx).text(cx), engine.port().to_string());
                assert!(!form.draft.read_only && !form.draft.production);
                assert!(form.testing.is_none());
                assert!(panel.connections.is_empty());
            });
            workspace.update_in(cx, |workspace, window, cx| workspace.hide_modal(window, cx));
            cx.run_until_parked();
            panel.read_with(cx, |panel, _| {
                assert!(panel.form.is_none() && panel.sources.is_empty())
            });
        }
    }
}
