use super::*;
use crate::shell::ShellTab;

pub(crate) struct ConnectionRequest {
    host: Host,
    revision: String,
    terminal: Option<(WeakEntity<ShellTab>, Uuid)>,
    target: Target,
    invalidated: async_channel::Receiver<()>,
    _subscriptions: Vec<gpui::Subscription>,
}

impl ConnectionRequest {
    pub(crate) async fn cancelled(&self) {
        self.invalidated.recv().await.ok();
    }

    pub(crate) fn current(&self, panel: &ServerPanel, cx: &App) -> bool {
        !self.invalidated.is_closed()
            && self.target.is_current(cx)
            && panel.current_thread(cx) == Some(self.target.thread_id())
            && panel
                .host(self.host.id, cx)
                .is_some_and(|host| host.session_id() == self.revision)
            && self.terminal.as_ref().is_none_or(|(tab, generation)| {
                tab.upgrade().is_some_and(|tab| {
                    let tab = tab.read(cx);
                    tab.generation == *generation
                        && tab.key == self.revision
                        && tab.ready_for_agent(cx)
                })
            })
    }

    #[cfg(unix)]
    fn start(self, panel: &mut ServerPanel, window: &mut Window, cx: &mut Context<ServerPanel>) {
        use server_core::host::ssh_program;
        let id = self.host.id;
        if !self.current(panel, cx)
            || panel.pending.contains_key(&id)
            || panel.links.contains_key(&id)
        {
            return;
        }
        let Some((source, generation)) = self.terminal.clone() else {
            return;
        };
        let Some(tab) = source.upgrade() else { return };
        let channel = || -> Result<Command> {
            let session = tab.read(cx).session.as_ref().context(EXPIRED)?;
            let mut command = Command::new(ssh_program()?);
            command.args(session.mux_args()?).args([
                "-oClearAllForwardings=yes",
                "-T",
                "-s",
                "--",
                &self.host.address,
                "sftp",
            ]);
            Ok(command)
        };
        let Ok(command) = channel() else {
            panel.failed("SSH session has ended", cx);
            return;
        };
        let mut bound = self.host.clone();
        if bound.auth == Auth::Alias {
            bound.revision = generation
        }
        let key = bound.session_id();
        let revision = self.revision.clone();
        let label = format!("{} · {}", bound.title(), bound.target());
        let task = cx.spawn_in(window, async move |panel, cx| {
            let result = Tokio::spawn_result(cx, async move {
                tokio::time::timeout(
                    Duration::from_secs(25),
                    Endpoint::connect(command, key, label),
                )
                .await?
            })
            .await;
            panel
                .update_in(cx, |panel, window, cx| {
                    panel.pending.remove(&id);
                    cx.notify();
                    if !self.current(panel, cx) || panel.links.contains_key(&id) {
                        if let Ok(endpoint) = result {
                            endpoint.close();
                        }
                        panel.failed(
                            "The SSH connection or conversation changed. Reopen the menu.",
                            cx,
                        );
                        return;
                    }
                    let Some(endpoint) = result.ok().filter(Endpoint::active) else {
                        panel.failed(
                            "Could not open SFTP on this SSH terminal. No access was granted.",
                            cx,
                        );
                        drop(window.prompt(
                            PromptLevel::Warning,
                            t("Could not open SFTP on this SSH terminal. No access was granted."),
                            None,
                            &[t("OK")],
                            cx,
                        ));
                        return;
                    };
                    let Some(session) = source
                        .upgrade()
                        .and_then(|tab| tab.update(cx, |tab, _| tab.session.take()))
                    else {
                        endpoint.close();
                        return;
                    };
                    // Only this terminal's release may tear down this link. A later reconnect
                    // of the same host receives a different generation.
                    panel.links.insert(
                        id,
                        Link {
                            configuration: self.revision,
                            host: bound,
                            endpoint: endpoint.clone(),
                            session,
                            generation,
                        },
                    );
                    panel
                        .queue
                        .update(cx, |queue, cx| queue.bind(endpoint.clone(), cx));
                    panel.grant_agent(endpoint.id(), endpoint.home().to_owned(), window, cx);
                })
                .log_err();
        });
        panel.pending.insert(id, (revision, task));
        panel.status = Some((t("Connecting to SFTP…").to_owned(), Color::Muted));
        cx.notify();
    }

    #[cfg(not(unix))]
    fn start(self, _panel: &mut ServerPanel, window: &mut Window, cx: &mut Context<ServerPanel>) {
        if self.host.auth == Auth::Alias {
            return;
        }
        let detail = format!(
            "{}\n{}",
            self.host.target(),
            t(
                "Agent needs a separate SFTP connection to this server. You may need to authenticate again."
            )
        );
        let answer = window.prompt(
            PromptLevel::Warning,
            t("Connect SFTP for Agent?"),
            Some(&detail),
            &[t("Cancel"), t("Connect")],
            cx,
        );
        cx.spawn_in(window, async move |panel, cx| {
            if answer.await != Ok(1) {
                return;
            }
            let id = self.host.id;
            panel
                .update_in(cx, |panel, window, cx| {
                    if self.current(panel, cx)
                        && !panel.links.contains_key(&id)
                        && !panel.pending.contains_key(&id)
                    {
                        panel.start_connection(self.host.clone(), false, Some(self), window, cx);
                    }
                })
                .log_err();
        })
        .detach();
    }
}

impl ServerPanel {
    pub(super) fn live_terminal(&self, id: Uuid, key: &str, cx: &App) -> Option<Entity<ShellTab>> {
        self.terminals
            .iter()
            .rev()
            .filter(|(host, _)| *host == id)
            .filter_map(|(_, tab)| tab.upgrade())
            .find(|tab| tab.read(cx).key == key && tab.read(cx).ready_for_agent(cx))
    }

    pub(super) fn connect_and_add(
        &mut self,
        server: &MenuServer,
        thread: EntityId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let terminal = match server.connection {
            MenuConnection::Terminal(generation) => {
                let Some(tab) = self.live_terminal(server.host, &server.session, cx) else {
                    return;
                };
                Some((tab.downgrade(), generation))
            }
            MenuConnection::Saved => None,
            _ => return,
        };
        let Some(host) = self.host(server.host, cx) else {
            return;
        };
        let Some(workspace) = self.workspace.upgrade() else {
            return;
        };
        let Ok(target) = self.selected_target(cx) else {
            self.failed(
                t("Open an editable Agent conversation in this trusted local workspace."),
                cx,
            );
            return;
        };
        if !target.is_current(cx) || target.thread_id() != thread {
            self.failed(
                "The SSH connection or conversation changed. Reopen the menu.",
                cx,
            );
            return;
        }
        let (invalidate, invalidated) = async_channel::bounded(1);
        let mut subscriptions = Vec::new();
        if let Some(agent) = workspace.read(cx).panel::<agent_ui::AgentPanel>(cx) {
            let invalidate = invalidate.clone();
            subscriptions.push(cx.observe(&agent, move |panel, _, cx| {
                if panel.current_thread(cx) != Some(thread) {
                    invalidate.close();
                }
            }));
        }
        if let Some(multi) = workspace
            .read(cx)
            .multi_workspace()
            .and_then(WeakEntity::upgrade)
        {
            subscriptions.push(cx.observe(&multi, move |panel, _, cx| {
                if panel.current_thread(cx) != Some(thread) {
                    invalidate.close();
                }
            }));
        }
        let request = ConnectionRequest {
            host,
            revision: server.session.clone(),
            terminal,
            target,
            invalidated,
            _subscriptions: subscriptions,
        };
        if request.terminal.is_some() {
            request.start(self, window, cx);
        } else {
            self.start_connection(request.host.clone(), false, Some(request), window, cx);
        }
    }
}
