use super::*;
use crate::shell::ShellTab;
use std::{cell::Cell, rc::Rc};

struct TerminalRequest {
    host: Host,
    revision: String,
    tab: WeakEntity<ShellTab>,
    generation: Uuid,
    thread: EntityId,
    invalidated: Rc<Cell<bool>>,
    _subscriptions: Vec<gpui::Subscription>,
}

impl TerminalRequest {
    fn current(&self, panel: &ServerPanel, cx: &App) -> bool {
        !self.invalidated.get()
            && panel.current_thread(cx) == Some(self.thread)
            && panel
                .host(self.host.id, cx)
                .is_some_and(|host| host.session_id() == self.revision)
            && self.tab.upgrade().is_some_and(|tab| {
                let tab = tab.read(cx);
                tab.generation == self.generation
                    && tab.key == self.revision
                    && tab.ready_for_agent(cx)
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
        let Some(tab) = self.tab.upgrade() else {
            return;
        };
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
            bound.revision = self.generation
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
                    let Some(session) = self
                        .tab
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
                            generation: self.generation,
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
            let wait = panel.update_in(cx, |panel, window, cx| {
                if !self.current(panel, cx)
                    || panel.links.contains_key(&id)
                    || panel.pending.contains_key(&id)
                {
                    return None;
                }
                let (sender, receiver) = futures::channel::oneshot::channel();
                let mut sender = Some(sender);
                let observation = cx.observe_self(move |panel, _| {
                    if !panel.pending.contains_key(&id)
                        && let Some(sender) = sender.take()
                    {
                        sender
                            .send(panel.links.get(&id).map(|link| link.generation))
                            .ok();
                    }
                });
                panel.connect(self.host.clone(), false, window, cx);
                Some((receiver, observation))
            });
            let Ok(Some((receipt, _observer))) = wait else {
                return;
            };
            let generation = futures::select! {
                ready=receipt.fuse()=>ready.ok().flatten(),
                _=cx.background_executor().timer(Duration::from_secs(220)).fuse()=>None,
            };
            let Some(generation) = generation else { return };
            panel
                .update_in(cx, |panel, window, cx| {
                    if !self.current(panel, cx) {
                        return;
                    }
                    let Some(link) = panel.links.get(&id).filter(|link| {
                        link.generation == generation
                            && link.configuration == self.revision
                            && link.endpoint.active()
                    }) else {
                        return;
                    };
                    let directory = link.endpoint.home().to_owned();
                    panel.grant_agent(&self.revision, directory, window, cx);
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

    pub(super) fn add_terminal_server(
        &mut self,
        server: &MenuServer,
        thread: EntityId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.live_terminal(server.host, &server.session, cx) else {
            return;
        };
        let Some(host) = self.host(server.host, cx) else {
            return;
        };
        let Some(workspace) = self.workspace.upgrade() else {
            return;
        };
        let invalidated = Rc::new(Cell::new(false));
        let mut subscriptions = Vec::new();
        if let Some(agent) = workspace.read(cx).panel::<agent_ui::AgentPanel>(cx) {
            let invalidated = invalidated.clone();
            subscriptions.push(cx.observe(&agent, move |panel, _, cx| {
                if panel.current_thread(cx) != Some(thread) {
                    invalidated.set(true)
                }
            }));
        }
        if let Some(multi) = workspace
            .read(cx)
            .multi_workspace()
            .and_then(WeakEntity::upgrade)
        {
            let invalidated = invalidated.clone();
            subscriptions.push(cx.observe(&multi, move |panel, _, cx| {
                if panel.current_thread(cx) != Some(thread) {
                    invalidated.set(true)
                }
            }));
        }
        let request = TerminalRequest {
            host,
            revision: server.session.clone(),
            tab: tab.downgrade(),
            generation: server.generation,
            thread,
            invalidated,
            _subscriptions: subscriptions,
        };
        request.start(self, window, cx);
    }
}
