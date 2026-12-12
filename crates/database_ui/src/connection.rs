use super::*;
use database_core::Route;
use gpui::{DismissEvent, PathPromptOptions, Subscription};
use ui::{ContextMenu, ContextMenuEntry, PopoverMenu};
use workspace::{DismissDecision, ModalView};

#[derive(Clone, Copy, PartialEq)]
enum Tab {
    General,
    Transport,
    Options,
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
    cfg!(any(target_os = "linux", target_os = "macos"))
        && matches!(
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
                    let prompt = choose_path(cx);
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
    cx: &mut App,
) -> futures::channel::oneshot::Receiver<anyhow::Result<Option<Vec<std::path::PathBuf>>>> {
    cx.prompt_for_paths(PathPromptOptions {
        files: true,
        directories: false,
        multiple: false,
        prompt: Some(t("Choose database file").into()),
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

pub(super) struct Form {
    draft: Source,
    tab: Tab,
    via_ssh: bool,
    cluster: bool,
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
                .w(px(108.))
                .flex_none()
                .child(Label::new(label).color(Color::Muted)),
        )
        .child(widget)
}
impl Form {
    fn saved(&self, cx: &App) -> Result<Saved> {
        let mut source = self.draft.clone();
        source.name = self.name.read(cx).text(cx).trim().to_string();
        source.database = self.database.read(cx).text(cx).trim().to_string();
        let group = self.group.read(cx).text(cx).trim().to_string();
        ensure!(group.len() <= 80 && !group.contains("://"), "Invalid group");
        if source.engine == Engine::Sqlite {
            source.user.clear();
            source.host.clear();
            source.port = 0;
            source.tls = false;
        } else {
            source.host = self.host.read(cx).text(cx).trim().to_string();
            source.port = self
                .port
                .read(cx)
                .text(cx)
                .parse()
                .context(t("Invalid port"))?;
            source.user = self.user.read(cx).text(cx).trim().to_string();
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
        source.validate()?;
        Ok(Saved {
            source,
            credential: false,
            group,
        })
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
            database: if engine == Engine::Redis {
                "0".into()
            } else {
                String::new()
            },
            user: String::new(),
            tls: false,
            read_only: true,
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
                read_only: true,
                tls: false,
                production: false,
            });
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
            &ssh_port, &peers,
        ]
        .into_iter()
        .map(|editor| {
            cx.subscribe(editor, |this, _, event, cx| {
                if matches!(event, EditorEvent::Edited { .. }) {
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
            tab: Tab::General,
            via_ssh: matches!(draft.route, Route::Ssh { .. }),
            cluster: matches!(draft.route, Route::Cluster { .. }),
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
        });
        cx.notify();
    }

    fn invalidate(&mut self, cx: &mut Context<Self>) {
        if let Some(form) = &mut self.form {
            form.dirty = true;
            form.testing = None;
        }
        self.status = None;
        cx.notify();
    }

    pub(super) fn form_key(
        &mut self,
        event: &gpui::KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(form) = &self.form else {
            return;
        };
        if self.saving {
            return;
        }
        let modifiers = event.keystroke.modifiers;
        match event.keystroke.key.as_str() {
            "escape" if !modifiers.modified() => {
                self.form = None;
                self.status = None;
                self.focus.focus(window, cx);
                cx.notify();
            }
            "tab" if modifiers.number_of_modifiers() == u8::from(modifiers.shift) => {
                let mut fields = vec![&form.name];
                match form.tab {
                    Tab::General if form.draft.engine == Engine::Sqlite => {
                        fields.push(&form.database)
                    }
                    Tab::General => fields.extend([
                        &form.host,
                        &form.port,
                        &form.user,
                        &form.password,
                        &form.database,
                    ]),
                    Tab::Options => fields.push(&form.group),
                    Tab::Transport if form.via_ssh => {
                        fields.extend([&form.bastion, &form.ssh_port, &form.ssh_user])
                    }
                    Tab::Transport if form.cluster => fields.push(&form.peers),
                    _ => {}
                }
                let Some(index) = fields
                    .iter()
                    .position(|field| field.focus_handle(cx).is_focused(window))
                else {
                    return;
                };
                let next = if modifiers.shift {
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

    fn submit(&mut self, test: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.saving {
            return;
        }
        let Some(form) = &self.form else {
            return;
        };
        let mut saved = match form.saved(cx) {
            Ok(saved) => saved,
            Err(error) => {
                self.error(t(&error.to_string()));
                cx.notify();
                return;
            }
        };
        let password = Zeroizing::new(form.password.read(cx).text(cx));
        let password =
            (!password.is_empty() && saved.source.engine != Engine::Sqlite).then_some(password);
        saved.credential = password.is_some()
            || self.sources.iter().any(|old| {
                old.credential && old.source.credential_key() == saved.source.credential_key()
            });
        if test {
            if form.testing.is_some() {
                return;
            }
            let task = Self::execute(
                Session::new(saved.source, Grant::None),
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
                form.testing = Some(cx.spawn(async move |this, cx| {
                    let result = task.await;
                    this.update(cx, |this, cx| {
                        match result {
                            Ok(_) => {
                                this.status =
                                    Some((t("Connection successful").into(), Color::Success))
                            }
                            Err(error) => this.error(t(&error.to_string())),
                        }
                        if let Some(form) = &mut this.form {
                            form.testing = None;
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
            form.testing = None;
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
                    console::history::clear(&store, &key)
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
                    && (remove || old != key)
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
        let mut fields = v_flex().w_full().gap_3();
        match form.tab {
            Tab::General => {
                if engine == Engine::Sqlite {
                    let path = form.database.clone();
                    fields = fields.child(row(
                        t("Database file"),
                        h_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_1()
                            .child(input(&form.database, cx))
                            .child(
                                IconButton::new("file", IconName::FolderOpen)
                                    .tooltip(Tooltip::text(t("Choose database file")))
                                    .on_click(move |_, window, cx| {
                                        let select = choose_path(cx);
                                        let path = path.clone();
                                        window
                                            .spawn(cx, async move |cx| {
                                                if let Ok(Ok(Some(paths))) = select.await
                                                    && let Some(selected) = paths.first()
                                                {
                                                    path.update_in(cx, |editor, window, cx| {
                                                        editor.set_text(
                                                            selected.to_string_lossy().into_owned(),
                                                            window,
                                                            cx,
                                                        )
                                                    })
                                                    .log_err();
                                                }
                                            })
                                            .detach();
                                    }),
                            ),
                    ));
                } else {
                    fields = fields
                        .child(row(
                            t("Host"),
                            h_flex()
                                .flex_1()
                                .min_w_0()
                                .gap_2()
                                .child(input(&form.host, cx))
                                .child(Label::new(t("Port")).color(Color::Muted))
                                .child(h_flex().w_20().child(input(&form.port, cx))),
                        ))
                        .child(labeled(t("Username"), &form.user, cx))
                        .child(labeled(
                            if engine == Engine::Elasticsearch
                                && form.user.read(cx).text(cx).is_empty()
                            {
                                t("API key")
                            } else {
                                t("Password")
                            },
                            &form.password,
                            cx,
                        ))
                        .child(labeled(
                            match engine {
                                Engine::Elasticsearch => t("Index (optional)"),
                                Engine::Redis => t("Database number"),
                                _ => t("Database"),
                            },
                            &form.database,
                            cx,
                        ));
                    if self
                        .sources
                        .iter()
                        .any(|s| s.source.id == form.draft.id && s.credential)
                    {
                        fields = fields.child(row(
                            "",
                            Label::new(t("Leave blank to reuse credentials for the same target"))
                                .color(Color::Muted)
                                .size(LabelSize::Small),
                        ));
                    }
                }
                fields = fields.child(row(
                    t("Access"),
                    h_flex()
                        .flex_wrap()
                        .gap_3()
                        .child(
                            ui::Checkbox::new(
                                "read-only",
                                (form.draft.read_only || form.draft.production).into(),
                            )
                            .disabled(form.draft.production)
                            .label(t("Read-only"))
                            .on_click(cx.listener(
                                |panel, _, _, cx| {
                                    if let Some(form) = &mut panel.form {
                                        form.draft.read_only = !form.draft.read_only;
                                        panel.invalidate(cx);
                                    }
                                },
                            )),
                        )
                        .child(
                            ui::Checkbox::new("production", form.draft.production.into())
                                .label(t("Production"))
                                .label_color(if form.draft.production {
                                    Color::Warning
                                } else {
                                    Color::Muted
                                })
                                .on_click(cx.listener(|panel, _, _, cx| {
                                    if let Some(form) = &mut panel.form {
                                        form.draft.production = !form.draft.production;
                                        panel.invalidate(cx);
                                    }
                                })),
                        ),
                ));
            }
            Tab::Options => {
                fields = fields
                    .child(labeled(t("Group"), &form.group, cx))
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
                fields = fields.child(row(
                    t("Security"),
                    ui::Checkbox::new("tls", form.draft.tls.into())
                        .disabled(form.via_ssh)
                        .label(t("Verified TLS"))
                        .on_click(cx.listener(|panel, _, _, cx| {
                            if let Some(form) = &mut panel.form {
                                form.draft.tls = !form.draft.tls;
                                panel.invalidate(cx);
                            }
                        })),
                ));
                if supports_ssh(engine) {
                    let toggle = ui::Checkbox::new("ssh", form.via_ssh.into())
                        .label(t("Use SSH agent"))
                        .disabled(form.cluster || form.draft.tls)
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
        let max_height = if engine == Engine::Sqlite {
            px(360.)
        } else {
            px(508.)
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
                                IconButton::new("new", IconName::Plus),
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
            (Tab::Options, t("Options")),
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
            .gap_3()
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
                    .child(
                        IconButton::new("close", IconName::Close)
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
        if let Some((message, color)) = &self.status {
            right = right.child(
                Label::new(message.clone())
                    .size(LabelSize::Small)
                    .color(*color),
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
                .child(
                    Button::new("test", t("Test connection"))
                        .color(Color::Accent)
                        .start_icon(Icon::new(IconName::BoltOutlined).size(IconSize::Small))
                        .disabled(form.testing.is_some() || self.saving)
                        .on_click(
                            cx.listener(|panel, _, window, cx| panel.submit(true, window, cx)),
                        ),
                )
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
                        .disabled(self.saving || form.testing.is_some())
                        .on_click(
                            cx.listener(|panel, _, window, cx| panel.submit(false, window, cx)),
                        ),
                ),
        );
        h_flex()
            .key_context("DatabaseConnection")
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
mod tests {
    use super::*;
    use gpui::TestAppContext;
    use settings::SettingsStore;

    #[gpui::test]
    async fn source_editor_is_a_workspace_modal_and_cancel_discards_fields(
        cx: &mut TestAppContext,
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
                assert!(form.draft.read_only && form.testing.is_none());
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
