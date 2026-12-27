mod aliases;
mod probe;
mod validation;
mod view;

use super::*;
use gpui::{DismissEvent, PathPromptOptions};
pub(super) use probe::show_challenge;
use server_core::host::{Direction, Tunnel, parse_port, valid_host};
use ui::{ContextMenu, PopoverMenu};
pub(super) use validation::validate_jumps;
use workspace::ModalView;

pub(super) fn composing(editor: &Entity<Editor>, cx: &App) -> bool {
    editor
        .read(cx)
        .text_highlights(editor::HighlightKey::InputComposition, cx)
        .is_some_and(|(_, ranges)| !ranges.is_empty())
}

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

#[derive(PartialEq, Clone, Copy)]
enum Page {
    Connection,
    Identity,
    Routing,
    Forwarding,
    Agent,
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
    aliases: Vec<aliases::Alias>,
    focus: FocusHandle,
    probe: Option<probe::Probe>,
    test_result: Option<(&'static str, Color)>,
    challenge: Option<Entity<transport::Challenge>>,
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
                    let mut form = ConnectionForm {
                        focus: cx.focus_handle(),
                        probe: None,
                        test_result: None,
                        challenge: None,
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
                    };
                    form.observe_fields(cx);
                    form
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
        if let Some(challenge) = &self.challenge {
            return challenge.focus_handle(cx);
        }
        match self.page {
            Page::Connection => self.address.focus_handle(cx),
            Page::Identity if matches!(self.draft.auth, Auth::Key | Auth::Certificate) => {
                self.key.focus_handle(cx)
            }
            Page::Routing => self.via.focus_handle(cx),
            Page::Forwarding => self.listen.focus_handle(cx),
            Page::Agent | Page::Identity => self.focus.clone(),
        }
    }
}
impl ConnectionForm {
    fn fields(&self) -> [&Entity<Editor>; 13] {
        [
            &self.address,
            &self.name,
            &self.port,
            &self.user,
            &self.key,
            &self.certificate,
            &self.group,
            &self.tags,
            &self.directory,
            &self.via,
            &self.listen,
            &self.target,
            &self.target_port,
        ]
    }

    fn observe_fields(&mut self, cx: &mut Context<Self>) {
        for editor in self.fields() {
            cx.subscribe(editor, |form, _, event, cx| {
                if matches!(event, editor::EditorEvent::Edited { .. }) {
                    form.reset_probe(cx);
                }
            })
            .detach();
        }
        if let Some(panel) = self.panel.upgrade() {
            let registry = panel.read(cx).registry.clone();
            cx.observe(&registry, |form, _, cx| form.reset_probe(cx))
                .detach();
        }
    }

    fn needs_parsing(&self, cx: &App) -> bool {
        let text = self.address.read(cx).text(cx);
        let text = text.trim();
        text.starts_with("ssh ")
            || text.contains('@')
            || text.starts_with("ssh://")
            || (!valid_host(text) && text.contains(':'))
    }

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
        let text = self.address.read(cx).text(cx);
        let value = text.trim();
        match Host::parse(value) {
            Ok(host)
                if !value.starts_with("ssh ")
                    && !value.contains('@')
                    && !value.starts_with("ssh://") =>
            {
                self.address
                    .update(cx, |editor, cx| editor.set_text(host.address, window, cx));
                self.port.update(cx, |editor, cx| {
                    editor.set_text(host.port.to_string(), window, cx)
                });
                if self.user.read(cx).text(cx).trim().is_empty() {
                    self.user
                        .update(cx, |editor, cx| editor.set_text(host.user, window, cx));
                }
                self.reset_probe(cx);
            }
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
        let mut effective = host.clone();
        if effective.via.is_empty() {
            effective.via = self.inherited(cx).unwrap_or_default();
        }
        effective.validate()?;
        validate_jumps(&effective)?;
        Ok(host)
    }
    fn submit(&mut self, terminal: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.probe.is_some()
            || self
                .fields()
                .into_iter()
                .any(|editor| composing(editor, cx))
        {
            return;
        }
        if self.needs_parsing(cx) {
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
        if !quick && validation::duplicate(&host, catalog) {
            self.error = Some(t(validation::DUPLICATE).to_owned());
            cx.notify();
            return;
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
                this.interface.favorites = false;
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
                    ensure!(
                        !validation::duplicate(&host, &registry.catalog),
                        validation::DUPLICATE
                    );
                    ensure!(
                        host.group.is_empty()
                            || registry.catalog.group_names().contains(&host.group),
                        "Group no longer exists"
                    );
                    validate_jumps(&registry.catalog.resolved(&host))?;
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
                        panel.interface.favorites = false;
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
    fn permission_action(&mut self, revoke: bool, window: &mut Window, cx: &mut Context<Self>) {
        let (Some(panel), Some(id)) = (self.panel.upgrade(), self.original) else {
            return;
        };
        if !revoke && !self.matches_saved(cx) {
            self.error = Some(t("Save changes before configuring project diagnostics.").into());
            cx.notify();
            return;
        }
        let Some(saved) = panel.read(cx).host(id, cx) else {
            return;
        };
        // Revocation uses a native prompt and does not need the modal slot.
        // Keep any unsaved edits when removing access to the saved profile.
        if !revoke {
            cx.emit(DismissEvent);
        }
        window.defer(cx, move |window, cx| {
            panel.update(cx, |panel, cx| {
                if panel.host(id, cx).is_none_or(|current| {
                    current.session_id() != saved.session_id() || current.name != saved.name
                }) {
                    panel.failed("Server list changed. Try again.", cx);
                } else if revoke {
                    panel.forget_diagnostics(id, window, cx);
                } else {
                    panel.configure_diagnostics(id, window, cx);
                }
            });
        });
    }

    fn matches_saved(&self, cx: &App) -> bool {
        let (Some(panel), Ok(host)) = (self.panel.upgrade(), self.collect(cx)) else {
            return false;
        };
        let catalog = &panel.read(cx).registry.read(cx).catalog;
        catalog.hosts.iter().any(|saved| {
            Some(saved.id) == self.original
                && saved.session_id() == host.session_id()
                && saved.name == host.name
                && saved.group == host.group
                && saved.directory == host.directory
                && saved.remember == host.remember
                && saved.tunnel == host.tunnel
                && saved.tags == host.tags
        })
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
                    ensure!(
                        file.metadata()?.len() <= 1024 * 1024,
                        "Select a config file"
                    );
                    let mut text = zeroize::Zeroizing::new(String::new());
                    file.take(1024 * 1024 + 1).read_to_string(&mut text)?;
                    ensure!(text.len() <= 1024 * 1024, "Select a config file");
                    anyhow::Ok(aliases::preview(&text))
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
            bindings: Vec::new(),
            saving_bindings: false,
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
    let group = cx
        .debug_bounds("new-group-button")
        .expect("New group button");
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
    let add = cx
        .debug_bounds("create-server-in-Staging")
        .expect("Add to group");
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
    let new_server = cx
        .debug_bounds("new-server-button")
        .expect("New server")
        .center();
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

#[cfg(test)]
mod tests;
