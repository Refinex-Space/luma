use super::*;
use askpass::{EncryptedPassword, PasswordProxy};
use futures::{StreamExt as _, channel::oneshot};
use gpui::{AsyncWindowContext, DismissEvent};
use server_core::host::{quoted_path, ssh_program};
use std::{
    ops::ControlFlow,
    process::Stdio,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    process::Command,
};
use workspace::ModalView;
use zeroize::Zeroizing;

pub(super) struct Link {
    pub host: Host,
    pub endpoint: Endpoint,
    pub generation: Uuid,
    pub session: Session,
    pub configuration: String,
}

impl Drop for Link {
    fn drop(&mut self) {
        self.endpoint.close();
    }
}
pub(super) struct TunnelSession {
    pub key: String,
    pub label: String,
    pub ready: bool,
    _task: Task<()>,
}

pub(super) struct Session {
    _proxy: PasswordProxy,
    _directory: tempfile::TempDir,
    pub(super) control: PathBuf,
    pub args: Vec<String>,
    pub env: collections::HashMap<String, String>,
    _prompts: Task<()>,
    save: Arc<Mutex<Option<EncryptedPassword>>>,
}

#[derive(Debug, PartialEq)]
struct HostIdentity {
    target: String,
    algorithm: String,
    fingerprint: String,
}

fn trust_prompt(prompt: &str) -> Option<HostIdentity> {
    let mut lines = prompt.trim().lines();
    let host = lines
        .next()?
        .strip_prefix("The authenticity of host '")?
        .strip_suffix("' can't be established.")?;
    let (name, address) = host
        .split_once(" (")
        .map_or((host, None), |(name, address)| {
            (name, address.strip_suffix(')'))
        });
    let target = if Some(name) == address { name } else { host };
    if target.is_empty()
        || !target
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b" .:[]-_()%".contains(&c))
    {
        return None;
    }
    let (algorithm, value) = lines.next()?.split_once(" key fingerprint is")?;
    if !matches!(
        algorithm,
        "ED25519" | "RSA" | "ECDSA" | "DSA" | "ED25519-SK" | "ECDSA-SK"
    ) {
        return None;
    }
    let fingerprint = match value.strip_prefix(':').unwrap_or(value).trim() {
        "" => lines.next()?.trim(),
        value => value,
    }
    .trim_end_matches('.');
    let hash = fingerprint.strip_prefix("SHA256:")?;
    if hash.len() != 43
        || !hash
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'+' | b'/'))
    {
        return None;
    }
    let question = lines.next_back()?.trim();
    if !matches!(
        question,
        "Are you sure you want to continue connecting (yes/no/[fingerprint])?"
            | "Are you sure you want to continue connecting (yes/no)?"
    ) {
        return None;
    }
    if lines.any(|line| line.contains("WARNING") || line.contains("SHA256:")) {
        return None;
    }
    Some(HostIdentity {
        target: target.into(),
        algorithm: algorithm.into(),
        fingerprint: fingerprint.into(),
    })
}

fn decode_prompt(frame: &str) -> Option<&str> {
    let prompt = frame.strip_suffix('\0')?;
    (!prompt.trim().is_empty()
        && prompt.len() <= 4096
        && !prompt.chars().any(|c| {
            (c.is_control() && !matches!(c, '\r' | '\n' | '\t'))
                || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        }))
    .then_some(prompt)
}

fn direct_password(prompt: &str, host: &Host) -> bool {
    host.may_store_password()
        && prompt.trim() == format!("{}@{}'s password:", host.user, host.address)
}

enum Authentication {
    Trust(HostIdentity),
    Input {
        editor: Entity<Editor>,
        hint: Option<String>,
    },
    InvalidIdentity,
}

pub(super) struct Challenge {
    title: &'static str,
    target: String,
    focus: FocusHandle,
    kind: Authentication,
    tx: Option<oneshot::Sender<EncryptedPassword>>,
}
impl EventEmitter<DismissEvent> for Challenge {}
impl Focusable for Challenge {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}
impl ModalView for Challenge {
    fn fade_out_background(&self) -> bool {
        true
    }
}

impl Challenge {
    #[cfg(all(test, target_os = "macos"))]
    pub(super) fn answer_fixture(
        &mut self,
        fingerprint: &str,
        accept: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<()> {
        ensure!(
            matches!(&self.kind, Authentication::Trust(identity) if identity.fingerprint == fingerprint),
            "Unexpected SSH challenge"
        );
        if accept {
            self.submit(window, cx);
        } else {
            cx.emit(DismissEvent);
        }
        Ok(())
    }

    fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let text = match &self.kind {
            Authentication::Trust(_) => Zeroizing::new("yes".to_owned()),
            Authentication::Input { editor, .. } => {
                let text = Zeroizing::new(editor.read(cx).text(cx));
                if text.is_empty() {
                    return;
                }
                editor.update(cx, |editor, cx| editor.clear(window, cx));
                text
            }
            Authentication::InvalidIdentity => return,
        };
        if let Ok(password) = EncryptedPassword::try_from(text.as_str())
            && let Some(tx) = self.tx.take()
        {
            tx.send(password).ok();
        }
        cx.emit(DismissEvent)
    }
}

impl Render for Challenge {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let input = matches!(self.kind, Authentication::Input { .. });
        let mut modal = v_flex()
            .elevation_3(cx)
            .w(px(if input { 380. } else { 480. }).min(window.viewport_size().width * 0.92))
            .p_4()
            .gap_3()
            .key_context("ServerAuthentication")
            .when(!input, |modal| modal.track_focus(&self.focus))
            .on_action(cx.listener(|this, _: &menu::Confirm, window, cx| {
                // Pressing Enter in the launching form must never approve a new key.
                if matches!(this.kind, Authentication::Input { .. }) {
                    this.submit(window, cx)
                }
            }))
            .on_action(cx.listener(|_, _: &menu::Cancel, _, cx| cx.emit(DismissEvent)))
            .child(
                v_flex()
                    .gap_1()
                    .child(
                        h_flex()
                            .gap_2()
                            .child(Icon::new(IconName::Lock).color(Color::Muted))
                            .child(Label::new(self.title).weight(gpui::FontWeight::SEMIBOLD)),
                    )
                    .child(
                        div()
                            .text_sm()
                            .text_color(cx.theme().colors().text_muted)
                            .child(self.target.clone()),
                    ),
            );
        let action = match &self.kind {
            Authentication::Trust(identity) => {
                let fingerprint = identity.fingerprint.clone();
                let copy = IconButton::new("copy-fingerprint", IconName::Copy)
                    .icon_size(IconSize::Small)
                    .aria_label(t("Copy fingerprint"))
                    .tooltip(Tooltip::text(t("Copy fingerprint")))
                    .on_click(move |_, _, cx| {
                        cx.write_to_clipboard(gpui::ClipboardItem::new_string(fingerprint.clone()))
                    });
                let heading = Label::new(format!(
                    "{} · {}",
                    t("Server fingerprint"),
                    identity.algorithm
                ))
                .size(LabelSize::Small)
                .color(Color::Muted);
                modal = modal
                    .child(div().text_sm().child(t("First connection. Check the fingerprint with your administrator before trusting this server.")))
                    .child(v_flex()
                        .gap_1()
                        .px_3()
                        .py_2()
                        .rounded_md()
                        .border_1()
                        .border_color(cx.theme().colors().border_variant)
                        .bg(cx.theme().colors().editor_background)
                        .child(h_flex().justify_between().child(heading).child(copy))
                        .child(div().font_buffer(cx).text_sm().child(identity.fingerprint.clone())));
                Some(t("Trust and connect"))
            }
            Authentication::Input { editor, hint } => {
                modal = modal
                    .when_some(hint.clone(), |modal, hint| {
                        modal.child(
                            div()
                                .id("server-interactive-prompt")
                                .max_h(window.viewport_size().height * 0.3)
                                .overflow_y_scroll()
                                .text_sm()
                                .child(hint),
                        )
                    })
                    .child(h_flex().w_full().child(connection::input(editor, cx)));
                Some(t("Continue"))
            }
            Authentication::InvalidIdentity => {
                modal = modal.child(Label::new(t("Could not verify the server fingerprint. Check the server address and try again.")).color(Color::Error));
                None
            }
        };
        modal.child(
            h_flex()
                .justify_end()
                .gap_2()
                .child(
                    Button::new("cancel", t("Cancel"))
                        .on_click(cx.listener(|_, _, _, cx| cx.emit(DismissEvent))),
                )
                .when_some(action, |row, action| {
                    row.child(
                        Button::new("confirm", action)
                            .style(ButtonStyle::Tinted(TintColor::Accent))
                            .on_click(cx.listener(|this, _, window, cx| this.submit(window, cx))),
                    )
                }),
        )
    }
}

pub(super) fn present(
    prompt: String,
    host: &Host,
    owner: &WeakEntity<Workspace>,
    tx: oneshot::Sender<EncryptedPassword>,
    window: &mut Window,
    cx: &mut App,
) {
    let Some(workspace) = owner.upgrade() else {
        return;
    };
    workspace.update(cx, |workspace, cx| {
        if workspace.has_active_modal(window, cx) {
            return;
        }
        workspace.toggle_modal(window, cx, |window, cx| {
            let prompt = prompt.trim();
            let mut target = host.target();
            let (title, kind) = if let Some(identity) = trust_prompt(prompt) {
                let direct = identity.target == format!("[{}]:{}", host.address, host.port)
                    || (identity.target == host.address && host.port == 22);
                if direct && host.auth != Auth::Alias {
                    if !host.name.is_empty() {
                        target = format!("{} · {}", host.name, target);
                    }
                } else {
                    target = identity.target.clone();
                }
                (t("Verify server identity"), Authentication::Trust(identity))
            } else if prompt.starts_with("The authenticity of host")
                || prompt.contains("key fingerprint is")
                || prompt.contains("continue connecting (yes/no")
            {
                (t("Verify server identity"), Authentication::InvalidIdentity)
            } else {
                let (title, placeholder, hint) = if let Some(user_host) = prompt
                    .strip_suffix("'s password:")
                    .filter(|s| !s.contains(['\n', '\r']))
                {
                    if user_host != format!("{}@{}", host.user, host.address) {
                        target = user_host.to_owned();
                    }
                    (t("SSH password"), t("Password"), None)
                } else if let Some(key) = prompt
                    .strip_prefix("Enter passphrase for key '")
                    .and_then(|key| key.strip_suffix("':"))
                {
                    (
                        t("Unlock private key"),
                        t("Passphrase"),
                        Some(key.to_owned()),
                    )
                } else if prompt.eq_ignore_ascii_case("password:") {
                    (t("SSH password"), t("Password"), None)
                } else {
                    (
                        t("SSH authentication"),
                        t("Response"),
                        Some(prompt.to_owned()),
                    )
                };
                let editor = connection::field("", placeholder, window, cx);
                editor.update(cx, |editor, cx| editor.set_masked(true, cx));
                (title, Authentication::Input { editor, hint })
            };
            let focus = match &kind {
                Authentication::Input { editor, .. } => editor.focus_handle(cx),
                _ => cx.focus_handle(),
            };
            Challenge {
                title,
                target,
                focus,
                kind,
                tx: Some(tx),
            }
        })
    });
}

impl Session {
    pub async fn prepare(
        host: &Host,
        owner: WeakEntity<Workspace>,
        can_save: bool,
        cx: &mut AsyncWindowContext,
    ) -> Result<Self> {
        let directory = tempfile::Builder::new().prefix("luma-ssh-").tempdir()?;
        let control = directory.path().join("c");
        let known = paths::data_dir().join("servers/known_hosts");
        let parent = known
            .parent()
            .context("Missing SSH storage folder")?
            .to_owned();
        cx.background_executor()
            .spawn(async move { std::fs::create_dir_all(parent) })
            .await?;
        let config = directory.path().join("config");
        let jump = !host.via.is_empty() && !host.via.contains("://");
        if jump {
            std::fs::write(
                &config,
                format!(
                    "Host *\n  StrictHostKeyChecking ask\n  UpdateHostKeys no\n  UserKnownHostsFile {}\n  ForwardAgent no\n  ForwardX11 no\n  ControlMaster no\n  ControlPath none\n  PermitLocalCommand no\n  ConnectTimeout 15\n",
                    quoted_path(&known)?
                ),
            )?;
        }
        let args = host.base_args(&known, jump.then_some(config.as_path()))?;
        let (send, mut receive) =
            futures::channel::mpsc::unbounded::<(String, oneshot::Sender<EncryptedPassword>)>();
        let save: Arc<Mutex<Option<EncryptedPassword>>> = Default::default();
        let prompts = cx.spawn({
            let host = host.clone();
            let save = save.clone();
            async move |cx| {
                let mut first = true;
                while let Some((prompt, tx)) = receive.next().await {
                    if tx.is_canceled() {
                        continue;
                    }
                    // PasswordProxy's read_until includes its terminator. No other embedded NUL is valid.
                    let Some(prompt) = decode_prompt(&prompt).map(str::to_owned) else {
                        continue;
                    };
                    let password = direct_password(&prompt, &host) && host.remember;
                    if password && first {
                        first = false;
                        if let Ok(Some((user, mut bytes))) =
                            zed_credentials_provider::system_keychain()
                                .read_credentials(&host.credential_key(), cx)
                                .await
                        {
                            use zeroize::Zeroize;
                            let result = std::str::from_utf8(&bytes)
                                .ok()
                                .and_then(|value| EncryptedPassword::try_from(value).ok());
                            bytes.zeroize();
                            if user == host.user
                                && let Some(secret) = result
                            {
                                let Ok(decision) = cx.update(|window, cx| {
                                    window.prompt(
                                        PromptLevel::Warning,
                                        t("Use saved SSH password?"),
                                        Some(&host.target()),
                                        &[
                                            t("Cancel"),
                                            t("Use saved password"),
                                            t("Enter manually"),
                                        ],
                                        cx,
                                    )
                                }) else {
                                    break;
                                };
                                match decision.await {
                                    Ok(1) => {
                                        tx.send(secret).ok();
                                        continue;
                                    }
                                    Ok(2) => {}
                                    _ => break,
                                }
                            }
                        }
                    }
                    let (reply, answer) = oneshot::channel();
                    if cx
                        .update(|window, cx| present(prompt, &host, &owner, reply, window, cx))
                        .is_err()
                    {
                        break;
                    }
                    let Ok(secret) = answer.await else {
                        break;
                    };
                    if password
                        && can_save
                        && let Ok(mut slot) = save.lock()
                    {
                        *slot = Some(secret.clone())
                    }
                    tx.send(secret).ok();
                }
            }
        });
        let executor = cx.background_executor().clone();
        let proxy = PasswordProxy::new(
            Box::new({
                let executor = executor.clone();
                move |prompt| {
                    let (tx, answer) = oneshot::channel();
                    if send.unbounded_send((prompt, tx)).is_err() {
                        return Task::ready(ControlFlow::Continue(Err(anyhow!(
                            "Authentication cancelled"
                        ))));
                    }
                    executor.spawn(async move {
                        ControlFlow::Continue(answer.await.context("Authentication cancelled"))
                    })
                }
            }),
            executor,
        )
        .await?;
        let mut env = collections::HashMap::default();
        {
            let script = proxy.script_path();
            let path: &std::ffi::OsStr = script.as_ref();
            env.insert("SSH_ASKPASS".into(), path.to_string_lossy().into_owned());
        }
        env.insert("SSH_ASKPASS_REQUIRE".into(), "force".into());
        env.insert("LC_ALL".into(), "C".into());
        #[cfg(windows)]
        {
            let socket = proxy.socket_path();
            env.insert(
                "ZED_ASKPASS_SOCKET".into(),
                socket.as_ref().to_string_lossy().into_owned(),
            );
        }
        Ok(Self {
            _proxy: proxy,
            _directory: directory,
            control,
            args,
            env,
            _prompts: prompts,
            save,
        })
    }
    pub fn sftp_command(&self, host: &Host) -> Result<Command> {
        let mut command = Command::new(ssh_program()?);
        #[cfg(unix)]
        {
            command
                .arg("-oControlMaster=yes")
                .arg("-oControlPersist=no")
                .arg("-S")
                .arg(&self.control);
        }
        command.args(&self.args).envs(&self.env).args([
            "-oClearAllForwardings=yes",
            "-T",
            "-s",
            "--",
            &host.address,
            "sftp",
        ]);
        Ok(command)
    }
    async fn remember(&self, host: &Host, cx: &mut AsyncWindowContext) -> Result<()> {
        let Some(secret) = self.save.lock().ok().and_then(|mut saved| saved.take()) else {
            return Ok(());
        };
        let text = Zeroizing::new(secret.decrypt(askpass::IKnowWhatIAmDoingAndIHaveReadTheDocs)?);
        zed_credentials_provider::system_keychain()
            .write_credentials(&host.credential_key(), &host.user, text.as_bytes(), cx)
            .await
            .map_err(|_| anyhow!("Cannot store system credentials"))
    }
}

impl Session {
    // If that socket disappears OpenSSH would otherwise silently reconnect.
    #[cfg(unix)]
    pub(super) fn mux_args(&self) -> Result<Vec<String>> {
        ensure!(self.control.exists(), "SSH session has ended");
        Ok(vec![
            "-F".into(),
            "none".into(),
            "-S".into(),
            self.control.to_string_lossy().into_owned(),
            "-oControlMaster=no".into(),
            "-oProxyCommand=/usr/bin/false".into(),
            "-oBatchMode=yes".into(),
            "-oStrictHostKeyChecking=yes".into(),
            "-oEscapeChar=none".into(),
        ])
    }
}

impl Link {
    #[cfg(unix)]
    pub fn mux_args(&self) -> Result<Vec<String>> {
        ensure!(self.endpoint.active(), "SSH session has ended");
        self.session.mux_args()
    }
    pub fn command(&self, command: &str) -> Result<Command> {
        ensure!(self.endpoint.active(), "SSH session has ended");
        let mut cmd = Command::new(ssh_program()?);
        #[cfg(unix)]
        cmd.args(self.mux_args()?);
        #[cfg(windows)]
        {
            ensure!(
                self.host.auth != Auth::Alias,
                "Use a managed SSH host for Agent commands on Windows"
            );
            cmd.arg("-oStrictHostKeyChecking=yes")
                .args(&self.session.args)
                .envs(&self.session.env);
        }
        cmd.args([
            "-T",
            "-oClearAllForwardings=yes",
            "--",
            &self.host.address,
            command,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
        Ok(cmd)
    }
}

impl ServerPanel {
    pub(super) fn connect(
        &mut self,
        host: Host,
        open: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let id = host.id;
        self.selected = Some(id);
        if let Some(link) = self.links.get(&id).filter(|l| l.endpoint.active()) {
            if open {
                let mode = if self
                    .host(id, cx)
                    .is_some_and(|saved| saved.directory != host.directory)
                {
                    browser::OpenMode::Folder
                } else {
                    browser::OpenMode::Resume
                };
                browser::open_with_mode(
                    cx.weak_entity(),
                    link.endpoint.clone(),
                    (!host.directory.is_empty()).then(|| PathBuf::from(&host.directory)),
                    mode,
                    window,
                    cx,
                );
                cx.notify();
            } else {
                self.success(t("SFTP connected"), cx)
            }
            return;
        }
        if self.pending.contains_key(&id) {
            return;
        }
        self.grants.remove(&id);
        self.links.remove(&id);
        self.status = Some((t("Connecting to SFTP…").to_owned(), Color::Muted));
        let key = host.session_id();
        let owner = self.workspace.clone();
        let task = cx.spawn_in(window, async move |this, cx| {
            let result = async {
                let session = Session::prepare(&host, owner, true, cx).await?;
                let command = session.sftp_command(&host)?;
                let mut bound = host.clone();
                // An alias may resolve through a different host or jump chain on its next use.
                if bound.auth == Auth::Alias {
                    bound.revision = Uuid::new_v4();
                }
                let key = bound.session_id();
                let label = format!(
                    "{}{} · {}",
                    if host.production {
                        format!("{} · ", t("Production"))
                    } else {
                        String::new()
                    },
                    host.title(),
                    host.target()
                );
                let endpoint = Tokio::spawn_result(cx, async move {
                    tokio::time::timeout(
                        Duration::from_secs(190),
                        Endpoint::connect(command, key, label),
                    )
                    .await
                    .context("SSH connection timed out.")?
                })
                .await?;
                ensure!(endpoint.active(), "SSH session has ended");
                let failed = session.remember(&host, cx).await.is_err();
                anyhow::Ok((
                    Link {
                        endpoint,
                        configuration: host.session_id(),
                        host: bound,
                        session,
                        generation: Uuid::new_v4(),
                    },
                    failed,
                ))
            }
            .await;
            this.update_in(cx, |this, window, cx| {
                this.pending.remove(&id);
                if this
                    .host(id, cx)
                    .is_none_or(|h| h.session_id() != host.session_id())
                {
                    return;
                }
                match result {
                    Err(error) => this.failed(&error.to_string(), cx),
                    Ok((link, credential_error)) => {
                        let endpoint = link.endpoint.clone();
                        let generation = link.generation;
                        this.links.insert(id, link);
                        this.queue
                            .update(cx, |queue, cx| queue.bind(endpoint.clone(), cx));
                        if credential_error {
                            this.failed("Cannot store system credentials", cx)
                        } else {
                            this.success(t("SFTP connected"), cx)
                        }
                        this.mark_recent(id, cx);
                        if open {
                            browser::open_with_mode(
                                cx.weak_entity(),
                                endpoint,
                                (!host.directory.is_empty()).then(|| PathBuf::from(host.directory)),
                                browser::OpenMode::Resume,
                                window,
                                cx,
                            )
                        }
                        cx.spawn(async move |panel, cx| {
                            loop {
                                cx.background_executor().timer(Duration::from_secs(2)).await;
                                let keep = panel
                                    .update(cx, |panel, cx| {
                                        let Some(link) = panel
                                            .links
                                            .get(&id)
                                            .filter(|l| l.generation == generation)
                                        else {
                                            return false;
                                        };
                                        if link.endpoint.active() {
                                            return true;
                                        }
                                        panel.grants.remove(&id);
                                        panel.links.remove(&id);
                                        panel.failed("SFTP disconnected.", cx);
                                        false
                                    })
                                    .unwrap_or(false);
                                if !keep {
                                    break;
                                }
                            }
                        })
                        .detach();
                    }
                }
            })
            .log_err();
        });
        self.pending.insert(id, (key, task));
        cx.notify()
    }

    pub(super) fn mark_recent(&mut self, id: Uuid, cx: &mut Context<Self>) {
        if !self.registry.read(cx).saving
            && self
                .registry
                .read(cx)
                .catalog
                .hosts
                .iter()
                .any(|h| h.id == id)
        {
            self.change(
                |catalog| {
                    if let Some(h) = catalog.hosts.iter_mut().find(|h| h.id == id) {
                        h.last_used = std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .unwrap_or_default()
                            .as_secs()
                    }
                },
                cx,
            );
        }
    }

    pub(super) fn tunnel(&mut self, host: Host, window: &mut Window, cx: &mut Context<Self>) {
        let id = host.id;
        if self.tunnels.remove(&id).is_some() {
            self.success(t("Tunnel closed"), cx);
            return;
        }
        let Some(rule) = &host.tunnel else {
            self.failed("Configure a port forward first", cx);
            return;
        };
        let Ok((flag, spec)) = rule.spec() else {
            self.failed("Invalid tunnel destination", cx);
            return;
        };
        let label = format!("{flag} {spec}");
        let key = host.session_id();
        let owner = self.workspace.clone();
        let task = cx.spawn_in(window, async move |this, cx| {
            let result = async {
                let session = Session::prepare(&host, owner, false, cx).await?;
                let mut cmd = Command::new(ssh_program()?);
                cmd.args(&session.args)
                    .args([
                        "-v",
                        "-oExitOnForwardFailure=yes",
                        "-N",
                        flag,
                        &spec,
                        "--",
                        &host.address,
                    ])
                    .envs(&session.env)
                    .kill_on_drop(true)
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::piped());
                let (send, mut ready) = futures::channel::mpsc::unbounded();
                let work = Tokio::spawn_result(cx, async move {
                    let mut child = cmd.spawn()?;
                    let mut reader =
                        BufReader::new(child.stderr.take().context("Cannot start tunnel")?).lines();
                    while let Some(line) = reader.next_line().await? {
                        if line.contains("Entering interactive session")
                            || line.contains(
                                "forwarding_success: all expected forwarding replies received",
                            )
                        {
                            send.unbounded_send(()).ok();
                        }
                    }
                    child.wait().await?;
                    anyhow::Ok(())
                });
                while ready.next().await.is_some() {
                    this.update(cx, |this, cx| {
                        if let Some(tunnel) = this.tunnels.get_mut(&id) {
                            tunnel.ready = true
                        }
                        this.success(t("SSH tunnel active"), cx);
                    })?;
                }
                work.await?;
                drop(session);
                anyhow::Ok(())
            }
            .await;
            this.update(cx, |this, cx| {
                this.tunnels.remove(&id);
                if result.is_err() {
                    this.failed("Cannot start tunnel", cx)
                } else {
                    this.failed(
                        "SSH tunnel stopped. Check the destination and listening port.",
                        cx,
                    )
                }
            })
            .log_err();
        });
        self.tunnels.insert(
            id,
            TunnelSession {
                key,
                label,
                ready: false,
                _task: task,
            },
        );
        cx.notify()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const FIRST_USE: &str = "The authenticity of host '[127.0.0.1]:2222 ([127.0.0.1]:2222)' can't be established.\nED25519 key fingerprint is:\nSHA256:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA\nThis key is not known by any other names.\nAre you sure you want to continue connecting (yes/no/[fingerprint])? ";
    #[test]
    fn openssh_multiline_host_key_is_never_a_password() {
        assert!(trust_prompt(FIRST_USE).is_some());
        assert!(trust_prompt(&FIRST_USE.replace("is:\n", "is: ")).is_some());
        assert!(
            trust_prompt(&FIRST_USE.replace("is:\n", "is ").replace("AAA\n", "AAA.\n")).is_some()
        );
        assert!(trust_prompt(&FIRST_USE.replace("SHA256:", "MD5:")).is_none());
        assert!(trust_prompt(&FIRST_USE.replace("AAAA", "")).is_none());
        assert!(trust_prompt(&format!("{FIRST_USE}\nPassword:")).is_none());
    }
    #[test]
    fn only_direct_password_prompts_can_use_keychain() {
        let mut host = Host::parse("demo@dev.example").expect("valid");
        host.auth = Auth::Password;
        assert!(direct_password("demo@dev.example's password: ", &host));
        assert!(!direct_password("Verification code:", &host));
        assert!(!direct_password("ops@dev.example's password:", &host));
        host.via = "gateway".into();
        assert!(!direct_password("demo@dev.example's password:", &host));
        assert!(trust_prompt("Enter password (yes/no)").is_none());
    }
}

#[test]
fn ssh_password_proxy_message_framing() {
    let mut host = Host::parse("demo@dev.example").expect("valid");
    host.auth = Auth::Password;
    let prompt = decode_prompt("demo@dev.example's password: \0").expect("valid frame");
    assert!(direct_password(prompt, &host));
    for malformed in [
        "demo@dev.example's password: ",
        "bad\0input\0",
        "\0",
        "fake\u{202e}input\0",
    ] {
        assert!(decode_prompt(malformed).is_none());
    }
}
