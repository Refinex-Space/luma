use super::*;
use std::time::Duration;
use transport::{Challenge, Login, Session};

pub(super) struct Probe {
    id: Uuid,
    _task: Task<()>,
}

pub(crate) fn show_challenge(
    workspace: &mut Workspace,
    id: Uuid,
    window: &mut Window,
    cx: &mut App,
    build: impl FnOnce(&mut Window, &mut Context<Challenge>) -> Challenge,
) {
    // The workspace has one modal slot. Only the unsaved probe with this random ID
    // may present its AskPass prompt inside the form that started it.
    if let Some(form) = workspace.active_modal::<ConnectionForm>(cx) {
        form.update(cx, |form, cx| {
            if form.probe.as_ref().is_none_or(|probe| probe.id != id) || form.challenge.is_some() {
                return;
            }
            let challenge = cx.new(|cx| build(window, cx));
            cx.subscribe_in(
                &challenge,
                window,
                |form, challenge, _: &DismissEvent, window, cx| {
                    if form.challenge.as_ref() == Some(challenge) {
                        form.challenge = None;
                        form.focus_handle(cx).focus(window, cx);
                        cx.notify();
                    }
                },
            )
            .detach();
            challenge.focus_handle(cx).focus(window, cx);
            form.challenge = Some(challenge);
            cx.notify();
        });
    } else if !workspace.has_active_modal(window, cx) {
        workspace.toggle_modal(window, cx, build);
    }
}

fn isolated(mut host: Host) -> Host {
    host.id = Uuid::new_v4();
    host.revision = Uuid::new_v4();
    host.remember = false;
    host.tunnel = None;
    host
}

async fn run(
    host: Host,
    owner: WeakEntity<Workspace>,
    cx: &mut gpui::AsyncWindowContext,
) -> Result<()> {
    let session = Session::prepare(&host, owner, Login::ReuseOnly, cx).await?;
    let command = session.sftp_command(&host)?;
    let key = host.session_id();
    let title = host.target();
    let endpoint = Tokio::spawn_result(cx, async move {
        tokio::time::timeout(
            Duration::from_secs(190),
            Endpoint::connect(command, key, title),
        )
        .await
        .context("SSH connection timed out.")?
    })
    .await?;
    let active = endpoint.active();
    endpoint.close();
    drop(session);
    ensure!(active, "SSH session has ended");
    Ok(())
}

fn failure(error: &anyhow::Error) -> &'static str {
    match error.to_string().as_str() {
        "SSH host key verification failed." => t("SSH host key verification failed."),
        "SSH authentication failed." => t("SSH authentication failed."),
        "SSH connection refused." => t("SSH connection refused."),
        "Could not resolve SSH host." => t("Could not resolve SSH host."),
        "SSH connection timed out." => t("SSH connection timed out."),
        "Could not start the SFTP subsystem." => t("Could not start the SFTP subsystem."),
        "Unsupported SFTP version." => t("Unsupported SFTP version."),
        _ => t("Connection test failed. Check the route, identity and SFTP subsystem."),
    }
}

impl ConnectionForm {
    pub(super) fn reset_probe(&mut self, cx: &mut Context<Self>) {
        self.probe = None;
        self.test_result = None;
        self.challenge = None;
        self.error = None;
        cx.notify();
    }

    pub(super) fn test_connection(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.reset_probe(cx);
        if self.needs_parsing(cx) {
            self.parse(window, cx);
            return;
        }
        let Some(panel) = self.panel.upgrade() else {
            return;
        };
        let host = match self.collect(cx) {
            Ok(host) => panel.read(cx).registry.read(cx).catalog.resolved(&host),
            Err(error) => {
                self.error = Some(t(&error.to_string()).into());
                return;
            }
        };
        let confirm = (host.auth == Auth::Alias).then(|| {
            window.prompt(
                PromptLevel::Warning,
                t("Confirm server settings"),
                Some(&format!(
                    "{}\n{}",
                    host.target(),
                    t("Trusted OpenSSH aliases can run local commands and use custom routes.")
                )),
                &[t("Cancel"), t("Continue")],
                cx,
            )
        });
        let owner = panel.read(cx).workspace.clone();
        let candidate = isolated(host);
        let id = candidate.id;
        let task = cx.spawn_in(window, async move |this, cx| {
            let result = if let Some(answer) = confirm
                && answer.await != Ok(1)
            {
                None
            } else {
                Some(run(candidate, owner, cx).await)
            };
            this.update_in(cx, |form, window, cx| {
                if form.probe.as_ref().is_none_or(|probe| probe.id != id) {
                    return;
                }
                form.probe = None;
                if form.challenge.take().is_some() {
                    form.focus_handle(cx).focus(window, cx);
                }
                form.test_result = result.map(|result| match result {
                    Ok(()) => (t("SSH and SFTP connected"), Color::Success),
                    Err(error) => (failure(&error), Color::Error),
                });
                cx.notify();
            })
            .log_err();
        });
        self.probe = Some(Probe { id, _task: task });
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probes_cannot_use_or_store_profile_credentials() -> Result<()> {
        let mut saved = Host::parse("ops@target.invalid")?;
        saved.auth = Auth::Password;
        saved.remember = true;
        let draft = isolated(saved.clone());
        assert_ne!(draft.id, saved.id);
        assert_ne!(draft.credential_key(), saved.credential_key());
        assert!(!draft.remember);
        assert!(draft.tunnel.is_none());
        assert_ne!(draft.id, isolated(saved).id);
        assert_eq!(
            failure(&anyhow!("sensitive diagnostic text")),
            t("Connection test failed. Check the route, identity and SFTP subsystem.")
        );
        Ok(())
    }
}

#[gpui::test]
async fn only_the_active_probe_can_present_askpass_in_the_unsaved_form(
    cx: &mut gpui::TestAppContext,
) {
    let (workspace, panel, registry, _temp, cx) = test_server_panel(cx).await;
    cx.update(|window, cx| show(panel, None, false, window, cx));
    cx.run_until_parked();
    let form = workspace
        .read_with(cx, |workspace, cx| {
            workspace.active_modal::<ConnectionForm>(cx)
        })
        .expect("form");
    let host = Host::parse("ops@draft.invalid").expect("profile");
    form.update(cx, |form, cx| {
        form.probe = Some(Probe {
            id: host.id,
            _task: Task::ready(()),
        });
        cx.notify();
    });
    let mut other = host.clone();
    other.id = Uuid::new_v4();
    for candidate in [other, host.clone()] {
        let (sender, receiver) = async_channel::bounded(1);
        cx.update(|window, cx| {
            transport::present(
                "Password:",
                (None, false),
                &candidate,
                &workspace.downgrade(),
                sender,
                window,
                cx,
            );
        });
        cx.run_until_parked();
        assert_eq!(
            form.read_with(cx, |form, _| form.challenge.is_some()),
            candidate.id == host.id
        );
        if candidate.id == host.id {
            cx.dispatch_action(menu::Cancel);
            cx.run_until_parked();
            assert!(form.read_with(cx, |form, _| form.challenge.is_none()));
        }
        assert!(receiver.is_closed());
    }
    assert_eq!(
        workspace.read_with(cx, |workspace, cx| workspace
            .active_modal::<ConnectionForm>(cx)),
        Some(form)
    );
    assert!(registry.read_with(cx, |registry, _| registry.catalog.hosts.is_empty()));
}
