use super::*;
use gpui::{DismissEvent, Subscription};
use server_core::host::{ssh_program, valid_label};
use settings::Settings;
use std::time::Duration;
use terminal::{TerminalBuilder, TerminalMode, terminal_settings::TerminalSettings};
use terminal_view::TerminalView;
use transport::Session;
use ui::{ContextMenu, PopoverMenu};
use workspace::{Item, ModalView, SplitDirection};

pub(super) struct ShellTab {
    panel: WeakEntity<ServerPanel>,
    instance: Host,
    pub key: String,
    view: Entity<TerminalView>,
    previous: Option<Entity<TerminalView>>,
    showing_previous: bool,
    path: Option<PathBuf>,
    connected: bool,
    pub(super) generation: Uuid,
    shared_generation: Option<Uuid>,
    pub(super) session: Option<Session>,
    _events: Subscription,
}

enum TerminalTarget {
    New { split: bool },
    Split(WeakEntity<ShellTab>, Uuid),
    Reconnect(WeakEntity<ShellTab>, Uuid),
}

pub(super) struct TerminalStart {
    pub(super) host: Uuid,
    pub(super) key: String,
    target: TerminalTarget,
    shared_generation: Option<Uuid>,
    _task: Task<()>,
}

impl TerminalStart {
    fn current(&self, panel: &ServerPanel, cx: &App) -> bool {
        if panel
            .host(self.host, cx)
            .is_none_or(|host| host.session_id() != self.key)
            || self.shared_generation.is_some_and(|generation| {
                panel.links.get(&self.host).is_none_or(|link| {
                    link.generation != generation
                        || link.configuration != self.key
                        || !link.endpoint.active()
                })
            })
        {
            return false;
        }
        let (tab, generation, connected) = match &self.target {
            TerminalTarget::New { .. } => return true,
            TerminalTarget::Split(tab, generation) => (tab, generation, true),
            TerminalTarget::Reconnect(tab, generation) => (tab, generation, false),
        };
        tab.upgrade().is_some_and(|tab| {
            let state = tab.read(cx);
            state.key == self.key
                && state.generation == *generation
                && state.connected == connected
                && panel.workspace.upgrade().is_some_and(|workspace| {
                    workspace
                        .read(cx)
                        .pane_for_item_id(tab.entity_id())
                        .is_some()
                })
        })
    }

    fn notify_target(&self, cx: &mut App) {
        if let TerminalTarget::Reconnect(tab, _) = &self.target {
            cx.notify(tab.entity_id());
        }
    }
}

fn directory_command(path: &Path) -> Option<String> {
    let text = path.to_str()?;
    if !text.starts_with('/') || !valid_label(text, 4096) {
        return None;
    }
    Some(format!("cd -- '{}'", text.replace('\'', "'\\''")))
}

#[cfg(unix)]
fn master_args(control: &Path, options: &[String]) -> Vec<String> {
    // OpenSSH uses the first option it sees. The normal connection options disable
    // sharing, so opt into the terminal's own private master ahead of those defaults.
    let mut args = vec![
        "-oControlMaster=yes".into(),
        "-oControlPersist=no".into(),
        "-S".into(),
        control.to_string_lossy().into_owned(),
    ];
    args.extend_from_slice(options);
    args
}

async fn build_terminal(
    panel: &WeakEntity<ServerPanel>,
    generation: Uuid,
    host: &Host,
    owner: WeakEntity<Workspace>,
    shared: Option<Vec<String>>,
    cx: &mut gpui::AsyncWindowContext,
) -> Result<(TerminalBuilder, Option<Session>)> {
    ensure!(
        panel.read_with(cx, |panel, cx| panel.starting(generation, cx))?,
        "SSH session has ended"
    );
    let (session, mut args, env) = match shared {
        Some(args) => (None, args, Default::default()),
        None => {
            let session = Session::prepare(host, owner, transport::Login::Terminal, cx).await?;
            ensure!(
                panel.read_with(cx, |panel, cx| panel.starting(generation, cx))?,
                "SSH session has ended"
            );
            #[cfg(unix)]
            let args = master_args(&session.control, &session.args);
            #[cfg(not(unix))]
            let args = session.args.clone();
            let env = session.env.clone();
            (Some(session), args, env)
        }
    };
    args.extend([
        "-oClearAllForwardings=yes".into(),
        "-tt".into(),
        "--".into(),
        host.address.clone(),
    ]);
    let program = ssh_program()?.to_string_lossy().into_owned();
    let shell = task::Shell::WithArguments {
        program,
        args,
        title_override: Some(host.title().to_string()),
    };
    let builder = cx
        .update(|window, cx| {
            let settings = TerminalSettings::get_global(cx);
            TerminalBuilder::new(
                dirs::home_dir(),
                TerminalMode::server(),
                shell,
                env,
                settings.cursor_shape,
                settings.alternate_scroll,
                settings.max_scroll_history_lines,
                Vec::new(),
                Duration::from_millis(settings.path_hyperlink_timeout_ms),
                true,
                window.window_handle().window_id().as_u64(),
                cx,
                Vec::new(),
                util::paths::PathStyle::Unix,
            )
        })?
        .await?;
    Ok((builder, session))
}

impl TerminalTarget {
    fn place(
        self,
        id: Uuid,
        workspace: &Entity<Workspace>,
        attach: impl FnOnce(&mut Context<ShellTab>) -> ShellTab,
        window: &mut Window,
        cx: &mut Context<ServerPanel>,
    ) -> Option<Entity<ShellTab>> {
        let item = match self {
            TerminalTarget::Reconnect(tab, _) => {
                let item = tab.upgrade()?;
                item.update(cx, |tab, cx| {
                    let focused = tab.focus_handle(cx).contains_focused(window, cx);
                    let mut next = attach(cx);
                    next.previous = Some(tab.view.clone());
                    *tab = next;
                    if focused {
                        tab.view.focus_handle(cx).focus(window, cx);
                    }
                    cx.notify();
                });
                item
            }
            target => {
                let item = cx.new(attach);
                cx.observe_release(&item, move |panel, tab, cx| {
                    panel.terminals.retain(|(_, tab)| tab.upgrade().is_some());
                    panel
                        .terminal_starts
                        .retain(|_, start| match &start.target {
                            TerminalTarget::New { .. } => true,
                            TerminalTarget::Split(_, generation)
                            | TerminalTarget::Reconnect(_, generation) => {
                                *generation != tab.generation
                            }
                        });
                    panel.release_terminal(id, tab.generation, cx);
                })
                .detach();
                workspace.update(cx, |workspace, cx| {
                    if matches!(target, TerminalTarget::New { split: false }) {
                        workspace.add_item_to_active_pane(
                            Box::new(item.clone()),
                            None,
                            true,
                            window,
                            cx,
                        )
                    } else {
                        workspace.split_item(
                            SplitDirection::Right,
                            Box::new(item.clone()),
                            window,
                            cx,
                        )
                    }
                });
                item
            }
        };
        Some(item)
    }
}

impl ServerPanel {
    fn release_terminal(&mut self, host: Uuid, generation: Uuid, cx: &mut Context<Self>) {
        if self
            .links
            .get(&host)
            .is_some_and(|link| link.generation == generation)
        {
            self.revoke_agent(host, cx);
            self.links.remove(&host);
        }
        cx.notify();
    }

    pub(super) fn terminal(
        &mut self,
        host: Host,
        path: Option<PathBuf>,
        split: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.start_terminal(host, path, TerminalTarget::New { split }, window, cx)
    }

    pub(super) fn terminal_pending(&self, id: Uuid) -> bool {
        self.terminal_starts.values().any(|start| start.host == id)
    }

    pub(super) fn cancel_terminal_start(&mut self, id: Uuid, cx: &mut Context<Self>) {
        self.terminal_starts.retain(|_, start| {
            if start.host == id {
                start.notify_target(cx);
                false
            } else {
                true
            }
        });
        cx.notify();
    }

    fn reconnect_request(&self, generation: Uuid) -> Option<Uuid> {
        self.terminal_starts.iter().find_map(|(id, start)| {
            matches!(&start.target, TerminalTarget::Reconnect(_, current) if *current == generation).then_some(*id)
        })
    }

    fn starting(&self, generation: Uuid, cx: &App) -> bool {
        self.terminal_starts
            .get(&generation)
            .is_some_and(|start| start.current(self, cx))
    }

    fn start_terminal(
        &mut self,
        host: Host,
        path: Option<PathBuf>,
        target: TerminalTarget,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let owner = self.workspace.clone();
        let id = host.id;
        let key = host.session_id();
        if self
            .host(id, cx)
            .is_none_or(|current| current.session_id() != key)
            || self
                .links
                .get(&id)
                .is_some_and(|link| link.configuration != key)
        {
            self.failed("Server settings changed. Open a new connection.", cx);
            return;
        }
        if let TerminalTarget::Reconnect(_, generation) = &target
            && self.reconnect_request(*generation).is_some()
        {
            return;
        }
        self.selected = Some(id);
        #[cfg(unix)]
        let shared = if let Some(link) = self.links.get(&id).filter(|link| link.endpoint.active()) {
            let Ok(args) = link.mux_args() else {
                self.failed("SSH session has ended", cx);
                return;
            };
            Some((link.generation, args))
        } else {
            None
        };
        #[cfg(not(unix))]
        let shared: Option<(Uuid, Vec<String>)> = None;
        let shared_generation = shared.as_ref().map(|(generation, _)| *generation);
        let path =
            path.or_else(|| (!host.directory.is_empty()).then(|| PathBuf::from(&host.directory)));
        self.status = None;
        let generation = Uuid::new_v4();
        let task = cx.spawn_in(window, async move |this, cx| {
            let result = build_terminal(
                &this,
                generation,
                &host,
                owner.clone(),
                shared.map(|(_, args)| args),
                cx,
            )
            .await;
            this.update_in(cx, |panel, window, cx| {
                let Some(start) = panel.terminal_starts.remove(&generation) else {
                    return;
                };
                start.notify_target(cx);
                cx.notify();
                if !start.current(panel, cx) {
                    panel.failed("SSH session has ended", cx);
                    return;
                }
                let Some(workspace) = owner.upgrade() else {
                    return;
                };
                let Ok((builder, session)) = result else {
                    panel.failed("Could not open SSH terminal", cx);
                    return;
                };
                let terminal = cx.new(|cx| builder.subscribe(cx));
                let project = workspace.read(cx).project().downgrade();
                let view = cx.new(|cx| {
                    TerminalView::new(terminal.clone(), owner, None, project, window, cx)
                });
                let weak_panel = cx.weak_entity();
                let attach = |cx: &mut Context<ShellTab>| {
                    let events = cx.subscribe(&terminal, move |this, _, event, cx| {
                        if generation != this.generation {
                            return;
                        }
                        match event {
                            terminal::Event::CloseTerminal => this.disconnect(cx),
                            terminal::Event::SelectionsChanged => cx.notify(),
                            _ => {}
                        }
                    });
                    ShellTab {
                        panel: weak_panel,
                        instance: host,
                        key: start.key,
                        path,
                        view,
                        connected: true,
                        previous: None,
                        showing_previous: false,
                        generation,
                        shared_generation,
                        session,
                        _events: events,
                    }
                };
                let Some(item) = start.target.place(id, &workspace, attach, window, cx) else {
                    return;
                };
                panel.terminals.retain(|(_, tab)| {
                    tab.entity_id() != item.entity_id() && tab.upgrade().is_some()
                });
                panel.terminals.push((id, item.downgrade()));
                panel.mark_recent(id, cx);
            })
            .log_err();
        });
        let start = TerminalStart {
            host: id,
            key,
            target,
            shared_generation,
            _task: task,
        };
        start.notify_target(cx);
        self.terminal_starts.insert(generation, start);
        cx.notify();
    }

    pub(super) fn open_project(
        &mut self,
        host: Host,
        path: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !path.has_root() {
            self.failed("Enter an absolute remote folder", cx);
            return;
        }
        let owner = self.workspace.clone();
        let answer=window.prompt(PromptLevel::Warning,t("Open remote project?"),
            Some(&format!("{}\n{}\n\n{}",host.target(),path.display(),t("Remote development opens a separate connection and may install the remote server."))),
            &[t("Cancel"),t("Open remote project")],cx);
        cx.spawn(async move |this, cx| {
            if answer.await != Ok(1) {
                return;
            }
            let connect = async {
                let workspace = owner.upgrade().context("Workspace closed")?;
                let state = workspace.read_with(cx, |workspace, _| workspace.app_state().clone());
                ensure!(
                    this.read_with(cx, |panel, cx| panel
                        .host(host.id, cx)
                        .is_some_and(|h| h.session_id() == host.session_id()))?,
                    "SSH session has ended"
                );
                let known = paths::data_dir().join("servers/known_hosts");
                if let Some(parent) = known.parent() {
                    smol::fs::create_dir_all(parent).await?;
                }
                let mut args = host.base_args(&known, Some(Path::new("none")))?;
                args.retain(|arg| {
                    !arg.starts_with("-oControl") && !arg.starts_with("-oRemoteCommand")
                });
                let options = remote::SshConnectionOptions {
                    host: host.address.clone().into(),
                    username: (!host.user.is_empty()).then_some(host.user.clone()),
                    port: (host.auth != Auth::Alias).then_some(host.port),
                    args: Some(args),
                    nickname: Some(host.title().into()),
                    ..Default::default()
                };
                recent_projects::open_remote_project(
                    remote::RemoteConnectionOptions::Ssh(options),
                    vec![path],
                    state,
                    workspace::OpenOptions::default(),
                    cx,
                )
                .await?;
                anyhow::Ok(())
            }
            .await;
            if connect.is_err() {
                this.update(cx, |panel, cx| {
                    panel.failed("Could not open remote project", cx)
                })
                .log_err();
            }
        })
        .detach()
    }
}

impl ShellTab {
    #[cfg(all(test, target_os = "macos"))]
    pub(super) fn test_output(&self, cx: &App) -> String {
        self.displayed()
            .read(cx)
            .terminal()
            .read(cx)
            .with_renderable_cells(|cells| {
                let mut text = String::new();
                let mut line = None;
                for cell in cells {
                    if line.is_some_and(|previous| previous != cell.point.line) {
                        text.push('\n');
                    }
                    line = Some(cell.point.line);
                    if !cell.cell.is_wide_char_spacer() {
                        text.push(cell.cell.character());
                    }
                }
                text
            })
    }

    #[cfg(all(test, target_os = "macos"))]
    pub(super) fn test_input(&self, text: &str, cx: &mut App) {
        if self.connected && !self.showing_previous {
            self.view
                .read(cx)
                .terminal()
                .clone()
                .update(cx, |terminal, _| terminal.input(text.as_bytes().to_vec()));
        }
    }

    pub(super) fn disconnect(&mut self, cx: &mut Context<Self>) {
        if self.connected {
            self.connected = false;
            self.session = None;
            let terminal = self.view.read(cx).terminal().clone();
            terminal.update(cx, |t, _| t.release_pty_resources());
            if let Some(panel) = self.panel.upgrade() {
                let host = self.instance.id;
                let generation = self.generation;
                cx.defer(move |cx| {
                    panel.update(cx, |panel, cx| panel.release_terminal(host, generation, cx))
                })
            }
            cx.notify();
        }
    }
    pub(super) fn ready_for_agent(&self, cx: &App) -> bool {
        if !self.connected
            || !self
                .view
                .read(cx)
                .terminal()
                .read(cx)
                .has_active_pty_resources()
        {
            return false;
        }
        #[cfg(unix)]
        {
            self.session
                .as_ref()
                .is_some_and(|session| session.control.exists())
        }
        #[cfg(not(unix))]
        {
            self.session.is_some() && self.instance.auth != Auth::Alias
        }
    }
    pub(super) fn live(&self) -> bool {
        self.connected
    }
    fn selection(&self, cx: &App) -> Option<String> {
        self.view
            .read(cx)
            .terminal()
            .read(cx)
            .selection_text()
            .filter(|s| !s.trim().is_empty())
            .map(str::to_owned)
    }
    fn insert(&self, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        if !self.connected || self.showing_previous || !valid_label(text, 8192) {
            return;
        }
        self.view
            .read(cx)
            .terminal()
            .clone()
            .update(cx, |terminal, _| terminal.input(text.as_bytes().to_vec()));
        self.view.focus_handle(cx).focus(window, cx);
    }
    pub(super) fn displayed(&self) -> &Entity<TerminalView> {
        if self.showing_previous
            && let Some(previous) = &self.previous
        {
            previous
        } else {
            &self.view
        }
    }

    pub(super) fn toggle_history(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.previous.is_some() {
            self.showing_previous = !self.showing_previous;
            self.focus_handle(cx).focus(window, cx);
            cx.notify();
        }
    }

    fn current_host(&self, panel: &mut ServerPanel, cx: &mut Context<ServerPanel>) -> Option<Host> {
        let id = self.instance.id;
        let host = panel
            .host(id, cx)
            .filter(|host| host.session_id() == self.key);
        if host.is_none()
            || panel
                .links
                .get(&id)
                .is_some_and(|link| link.configuration != self.key)
        {
            panel.failed("Server settings changed. Open a new connection.", cx);
            return None;
        }
        if self.connected
            && self.shared_generation.is_some_and(|generation| {
                panel
                    .links
                    .get(&id)
                    .is_none_or(|link| link.generation != generation || !link.endpoint.active())
            })
        {
            panel.failed("SSH session has ended", cx);
            return None;
        }
        host
    }

    pub(super) fn new_tab(&self, split: bool, window: &mut Window, cx: &mut Context<Self>) {
        if split != self.connected || self.showing_previous {
            return;
        }
        let target = if split {
            TerminalTarget::Split(cx.weak_entity(), self.generation)
        } else {
            TerminalTarget::Reconnect(cx.weak_entity(), self.generation)
        };
        self.panel
            .update(cx, |panel, cx| {
                if let Some(host) = self.current_host(panel, cx) {
                    let path = self.path_for(&host, panel);
                    panel.start_terminal(host, path, target, window, cx)
                }
            })
            .log_err();
    }

    fn path_for(&self, host: &Host, panel: &ServerPanel) -> Option<PathBuf> {
        // A fresh alias connection can resolve to a different machine.
        if host.auth == Auth::Alias
            && !panel.links.get(&host.id).is_some_and(|link| {
                link.endpoint.active()
                    && (link.generation == self.generation
                        || self.shared_generation == Some(link.generation))
            })
        {
            return None;
        }
        self.path.clone()
    }

    pub(super) fn open_files(&self, window: &mut Window, cx: &mut Context<Self>) {
        self.panel
            .update(cx, |panel, cx| {
                if let Some(mut host) = self.current_host(panel, cx) {
                    if let Some(path) = self.path_for(&host, panel)
                        && let Some(dir) = path.to_str()
                    {
                        host.directory = dir.to_owned()
                    }
                    panel.connect(host, true, window, cx)
                }
            })
            .log_err();
    }
}

impl EventEmitter<()> for ShellTab {}
impl Focusable for ShellTab {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.displayed().focus_handle(cx)
    }
}
impl Item for ShellTab {
    type Event = ();
    fn tab_content_text(&self, _: usize, _: &App) -> SharedString {
        format!("SSH · {}", self.instance.title()).into()
    }
    fn tab_icon(&self, _: &Window, _: &App) -> Option<Icon> {
        Some(Icon::new(IconName::Terminal))
    }
    fn tab_tooltip_text(&self, _: &App) -> Option<SharedString> {
        Some(self.instance.target().into())
    }
    fn show_toolbar(&self) -> bool {
        false
    }
    fn can_split(&self) -> bool {
        false
    }
}

impl Render for ShellTab {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let generation = self.generation;
        let cd = self.path.as_deref().and_then(directory_command);
        let weak = cx.weak_entity();
        let menu = PopoverMenu::new("ssh-snippets")
            .trigger_with_tooltip(
                IconButton::new("commands", IconName::Notepad),
                Tooltip::text(t("Command snippets")),
            )
            .menu(move |window, cx| {
                let tab = weak.upgrade()?;
                let panel = tab.read(cx).panel.upgrade()?;
                let entries = panel.read(cx).registry.read(cx).catalog.snippets.clone();
                Some(ContextMenu::build(window, cx, move |mut menu, _, _| {
                    let registry = panel.clone();
                    menu = menu.entry(t("New snippet…"), None, move |window, cx| {
                        SavePreset::show(registry.clone(), None, window, cx)
                    });
                    if !entries.is_empty() {
                        menu = menu.separator().header(t("Insert without running"))
                    }
                    for (label, body) in entries {
                        let item = tab.downgrade();
                        let remove = panel.clone();
                        menu = menu
                            .entry(label.clone(), None, move |window, cx| {
                                if let Some(item) = item.upgrade() {
                                    item.update(cx, |item, cx| {
                                        if item.generation == generation {
                                            item.insert(&body, window, cx);
                                        }
                                    })
                                }
                            })
                            .entry(
                                format!("{} · {}", t("Remove"), label),
                                None,
                                move |_, cx| {
                                    remove.update(cx, |p, cx| {
                                        p.change(
                                            |c| {
                                                c.snippets.remove(&label);
                                            },
                                            cx,
                                        );
                                    });
                                },
                            );
                    }
                    menu
                }))
            });
        let share = self.selection(cx).is_some();
        let mut toolbar = h_flex()
            .w_full()
            .px_2()
            .gap_1()
            .py_1()
            .flex_wrap()
            .border_b_1()
            .border_color(cx.theme().colors().border)
            .child(
                Label::new(self.instance.target())
                    .size(LabelSize::Small)
                    .color(if self.instance.production {
                        Color::Warning
                    } else {
                        Color::Muted
                    })
                    .truncate(),
            )
            .child(div().flex_1())
            .when(self.previous.is_some(), |bar| {
                bar.child(
                    Button::new(
                        "previous-output",
                        if self.showing_previous {
                            t("Back to terminal")
                        } else {
                            t("Previous output")
                        },
                    )
                    .label_size(LabelSize::Small)
                    .on_click(cx.listener(|this, _, window, cx| this.toggle_history(window, cx))),
                )
            });
        if self.showing_previous {
            return v_flex()
                .size_full()
                .child(toolbar.child(Label::new(t("Previous output")).color(Color::Muted)))
                .child(
                    div()
                        .min_h_0()
                        .flex_1()
                        .w_full()
                        .child(self.displayed().clone()),
                );
        }
        toolbar = if self.connected {
            toolbar
                .when_some(cd, |bar, cd| {
                    bar.child(
                        Button::new("directory", t("Insert cd"))
                            .label_size(LabelSize::Small)
                            .tooltip(Tooltip::text(cd.clone()))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                if this.generation == generation {
                                    this.insert(&cd, window, cx)
                                }
                            })),
                    )
                })
                .child(menu)
                .child(
                    IconButton::new("split-ssh", IconName::Split)
                        .tooltip(Tooltip::text(t("Split SSH terminal")))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            if this.generation == generation {
                                this.new_tab(true, window, cx)
                            }
                        })),
                )
                .child(
                    IconButton::new("share-ssh", IconName::Sparkle)
                        .tooltip(Tooltip::text(t("Add selection to Agent")))
                        .disabled(!share)
                        .on_click(cx.listener(|this, _, window, cx| {
                            if let Some(text) = this.selection(cx)
                                && let Some(panel) = this.panel.upgrade()
                            {
                                share_selection(
                                    panel.read(cx).workspace.clone(),
                                    crate::ops::SelectionSource::Terminal(this.instance.target()),
                                    text,
                                    window,
                                    cx,
                                );
                            }
                        })),
                )
                .child(
                    IconButton::new("terminate-ssh", IconName::Power)
                        .tooltip(Tooltip::text(t("Disconnect terminal")))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if this.generation == generation {
                                this.disconnect(cx);
                            }
                        })),
                )
        } else if let Some(request) = self
            .panel
            .upgrade()
            .and_then(|panel| panel.read(cx).reconnect_request(generation))
        {
            toolbar
                .child(Label::new(t("Connecting…")).color(Color::Muted))
                .child(
                    Button::new("cancel-reconnect", t("Cancel")).on_click(cx.listener(
                        move |this, _, _, cx| {
                            this.panel
                                .update(cx, |panel, cx| {
                                    panel.terminal_starts.remove(&request);
                                    cx.notify();
                                })
                                .log_err();
                            cx.notify();
                        },
                    )),
                )
        } else {
            toolbar
                .child(Label::new(t("Disconnected")).color(Color::Muted))
                .child(
                    Button::new("reconnect", t("Reconnect")).on_click(cx.listener(
                        move |this, _, window, cx| {
                            if this.generation == generation {
                                this.new_tab(false, window, cx)
                            }
                        },
                    )),
                )
        };
        v_flex()
            .size_full()
            .child(
                toolbar.child(
                    Button::new("file-mode", t("Files"))
                        .label_size(LabelSize::Small)
                        .start_icon(Icon::new(IconName::Folder).size(IconSize::Small))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            if this.generation == generation {
                                this.open_files(window, cx)
                            }
                        })),
                ),
            )
            .child(div().min_h_0().flex_1().w_full().child(self.view.clone()))
    }
}

pub(super) struct SavePreset {
    panel: WeakEntity<ServerPanel>,
    name: Entity<Editor>,
    body: Entity<Editor>,
    layout: Option<Vec<Uuid>>,
    error: Option<String>,
}

fn preset_has_credentials(label: &str, body: Option<&str>) -> bool {
    server_core::policy::contains_credential(label)
        || body.is_some_and(server_core::policy::contains_credential)
}

impl SavePreset {
    pub(super) fn show(
        panel: Entity<ServerPanel>,
        layout: Option<Vec<Uuid>>,
        window: &mut Window,
        cx: &mut App,
    ) {
        let owner = panel.read(cx).workspace.clone();
        window.defer(cx, move |window, cx| {
            owner
                .update(cx, |workspace, cx| {
                    workspace.toggle_modal(window, cx, |window, cx| Self {
                        panel: panel.downgrade(),
                        layout,
                        name: connection::field("", t("Name"), window, cx),
                        body: connection::field("", t("Command"), window, cx),
                        error: None,
                    });
                })
                .log_err();
        });
    }
    fn submit(&mut self, cx: &mut Context<Self>) {
        let label = self.name.read(cx).text(cx).trim().to_owned();
        let body = self.body.read(cx).text(cx);
        if preset_has_credentials(&label, self.layout.is_none().then_some(body.as_str())) {
            self.error = Some(t("Remove credentials before saving.").into());
            cx.notify();
            return;
        }
        if !valid_label(&label, 100)
            || label.is_empty()
            || self.layout.as_ref().is_some_and(|ids| ids.is_empty())
            || (self.layout.is_none() && (body.trim().is_empty() || !valid_label(&body, 2048)))
        {
            self.error = Some(t("Check the name and content.").into());
            cx.notify();
            return;
        }
        let layout = self.layout.clone();
        if self
            .panel
            .update(cx, |panel, cx| {
                let book = &panel.registry.read(cx).catalog;
                if if layout.is_some() {
                    book.layouts.contains_key(&label)
                } else {
                    book.snippets.contains_key(&label)
                } {
                    return false;
                }
                panel.change(
                    |book| {
                        if let Some(ids) = layout {
                            book.layouts.insert(label, ids);
                        } else {
                            book.snippets.insert(label, body);
                        }
                    },
                    cx,
                )
            })
            .unwrap_or(false)
        {
            cx.emit(DismissEvent)
        } else {
            self.error = Some(t("Choose another name and try again.").into());
            cx.notify()
        }
    }
}
impl ModalView for SavePreset {}
impl EventEmitter<DismissEvent> for SavePreset {}
impl Focusable for SavePreset {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.name.focus_handle(cx)
    }
}
impl Render for SavePreset {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .p_4()
            .gap_3()
            .w(px(420.))
            .elevation_3(cx)
            .on_action(cx.listener(|this, _: &menu::Confirm, _, cx| this.submit(cx)))
            .on_action(cx.listener(|_, _: &menu::Cancel, _, cx| cx.emit(DismissEvent)))
            .child(Label::new(if self.layout.is_some() {
                t("Save terminal layout")
            } else {
                t("New command snippet")
            }))
            .child(h_flex().child(connection::input(&self.name, cx)))
            .when(self.layout.is_none(), |view| {
                view.child(h_flex().child(connection::input(&self.body, cx)))
                    .child(
                        Label::new(t("Stored locally. Do not include secrets."))
                            .color(Color::Muted)
                            .size(LabelSize::Small),
                    )
            })
            .when_some(self.error.as_ref(), |v, e| {
                v.child(Label::new(e.clone()).color(Color::Error))
            })
            .child(
                h_flex()
                    .justify_end()
                    .gap_1()
                    .child(
                        Button::new("cancel", t("Cancel"))
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(DismissEvent))),
                    )
                    .child(
                        Button::new("save", t("Save"))
                            .on_click(cx.listener(|this, _, _, cx| this.submit(cx))),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[gpui::test]
    async fn cancelled_terminal_starts_are_scoped_to_the_host_and_configuration(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.executor().allow_parking();
        cx.update(gpui_tokio::init);
        agent_ui::test_support::init_test(cx);
        let files = fs::FakeFs::new(cx.executor());
        let temp = tempfile::tempdir().expect("test directory");
        cx.update(|cx| {
            <dyn fs::Fs>::set_global(files.clone(), cx);
            let queue = cx.new(|cx| Queue::new_at(temp.path().join("history"), cx));
            let registry = cx.new(|_| Registry {
                queue,
                catalog: Default::default(),
                loaded: true,
                saving: false,
                error: None,
                right: false,
                generation: 0,
            });
            cx.set_global(Servers(registry));
        });
        let project = project::Project::test(files, [], cx).await;
        let (multi, cx) = cx
            .add_window_view(|window, cx| workspace::MultiWorkspace::test_new(project, window, cx));
        let workspace = multi.read_with(cx, |multi, _| multi.workspace().clone());
        let panel = workspace.update_in(cx, |workspace, window, cx| {
            add_to_workspace(workspace, window, cx);
            workspace.panel::<ServerPanel>(cx).expect("server panel")
        });
        let host = Host {
            address: "fixture.invalid".into(),
            user: "deploy".into(),
            ..Host::default()
        };
        let other = Host {
            id: Uuid::new_v4(),
            ..host.clone()
        };
        panel.update_in(cx, |panel, window, cx| {
            panel.temporary.extend([host.clone(), other.clone()]);
            panel.terminal(host.clone(), None, false, window, cx);
            panel.terminal(host.clone(), None, true, window, cx);
            panel.terminal(other.clone(), None, false, window, cx);
            assert_eq!(panel.terminal_starts.len(), 3);
            panel.cancel_terminal_start(host.id, cx);
            assert!(!panel.terminal_pending(host.id));
            assert!(panel.terminal_pending(other.id));
            panel.terminal(host.clone(), None, false, window, cx);
            panel.temporary.retain(|saved| saved.id == host.id);
            panel.refresh_catalog(cx);
            assert!(!panel.terminal_pending(other.id));
            assert!(panel.terminal_pending(host.id));
            panel.temporary.first_mut().expect("remaining host").user = "changed".into();
            panel.refresh_catalog(cx);
            assert!(!panel.terminal_pending(host.id));
            panel.terminal(host.clone(), None, false, window, cx);
            assert!(!panel.terminal_pending(host.id));
            assert!(matches!(panel.status, Some((_, Color::Error))));
        });
        cx.run_until_parked();
        assert!(workspace.read_with(cx, |workspace, cx| {
            workspace.items_of_type::<ShellTab>(cx).next().is_none()
        }));
    }

    #[test]
    fn snippets_never_store_obvious_credentials() {
        assert!(!preset_has_credentials(
            "Nginx",
            Some("systemctl status nginx")
        ));
        for command in [
            "command --password synthetic",
            "TOKEN=example tool",
            "Authorization: Bearer synthetic",
        ] {
            assert!(preset_has_credentials("Example", Some(command)));
            assert!(preset_has_credentials(command, None));
        }
    }

    #[cfg(unix)]
    #[test]
    fn terminal_master_uses_only_its_own_socket() {
        let args = master_args(
            Path::new("/fixture/socket"),
            &["-oControlMaster=no".into(), "-oControlPath=none".into()],
        );
        assert!(args.starts_with(&[
            "-oControlMaster=yes".into(),
            "-oControlPersist=no".into(),
            "-S".into(),
            "/fixture/socket".into()
        ]));
    }

    #[test]
    fn shell_paths_only_insert_quoted_text() {
        assert_eq!(
            directory_command(Path::new("/srv/user's app")).as_deref(),
            Some("cd -- '/srv/user'\\''s app'")
        );
        assert!(directory_command(Path::new("/srv/line\nnext")).is_none());
    }
}

impl ServerPanel {
    pub(super) fn restore_layout(
        &mut self,
        hosts: Vec<Host>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let targets = hosts
            .iter()
            .map(Host::target)
            .collect::<Vec<_>>()
            .join("\n");
        let answer = window.prompt(
            PromptLevel::Warning,
            t("Open these SSH terminals?"),
            Some(&targets),
            &[t("Cancel"), t("Open")],
            cx,
        );
        cx.spawn_in(window, async move |panel, cx| {
            if answer.await != Ok(1) {
                return;
            }
            for (index, host) in hosts.into_iter().enumerate() {
                if panel
                    .update_in(cx, |panel, window, cx| {
                        if panel
                            .host(host.id, cx)
                            .is_some_and(|target| target.session_id() == host.session_id())
                        {
                            panel.terminal(host, None, index == 1, window, cx)
                        }
                    })
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach()
    }
}
