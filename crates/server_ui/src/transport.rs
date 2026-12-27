use super::*;
use askpass::{EncryptedPassword, PasswordProxy};
use futures::{FutureExt as _, StreamExt as _, channel::oneshot};
use gpui::{AsyncWindowContext, DismissEvent};
use server_core::host::{quoted_path, ssh_program};
use std::{cell::Cell, ops::ControlFlow, process::Stdio, rc::Rc, time::Duration};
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
    pub(super) pin: Option<String>,
    #[cfg(unix)]
    master: Option<tokio::process::Child>,
    authentication: Option<(PasswordProxy, Task<()>)>,
    _directory: tempfile::TempDir,
    pub(super) control: PathBuf,
    pub args: Vec<String>,
    pub env: collections::HashMap<String, String>,
    save: Rc<Cell<Option<EncryptedPassword>>>,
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
        && prompt
            .trim_end_matches(' ')
            .strip_suffix("'s password:")
            .and_then(|target| target.split_once('@'))
            .is_some_and(|(user, address)| {
                user == host.user && address.eq_ignore_ascii_case(&host.address)
            })
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Login {
    Sftp,
    Terminal,
    ReuseOnly,
}

fn current_password_target(host: &Host, cx: &gpui::AsyncApp) -> bool {
    host.remember
        && host.may_store_password()
        && cx.update(|cx| {
            let Some(servers) = cx.try_global::<Servers>() else {
                return false;
            };
            let catalog = &servers.0.read(cx).catalog;
            catalog
                .hosts
                .iter()
                .find(|saved| saved.id == host.id)
                .is_some_and(|saved| {
                    saved.remember && catalog.resolved(saved).session_id() == host.session_id()
                })
        })
}

pub(super) fn keychain(
    _cx: &gpui::AsyncApp,
) -> std::sync::Arc<dyn credentials_provider::CredentialsProvider> {
    #[cfg(test)]
    if let Some(provider) = _cx.update(|cx| {
        cx.try_global::<zed_credentials_provider::ZedCredentialsProvider>()
            .map(|provider| provider.0.clone())
    }) {
        return provider;
    }
    zed_credentials_provider::system_keychain()
}

async fn read_password(host: &Host, cx: &gpui::AsyncApp) -> Result<Option<EncryptedPassword>> {
    let Some((user, bytes)) = keychain(cx)
        .read_credentials(&host.credential_key(), cx)
        .await?
    else {
        return Ok(None);
    };
    let bytes = Zeroizing::new(bytes);
    let value = std::str::from_utf8(&bytes)?;
    ensure!(
        user == host.user && !value.is_empty() && !value.contains(['\0', '\n', '\r']),
        "Invalid SSH credential"
    );
    Ok(Some(EncryptedPassword::try_from(value)?))
}

fn save_password(host: Host, secret: EncryptedPassword, cx: &mut AsyncWindowContext) {
    // Finish a started keychain mutation even if the originating tab is closed during the write.
    cx.spawn(async move |cx| {
        if !current_password_target(&host, cx) {
            return;
        }
        let key = host.credential_key();
        let provider = keychain(cx);
        let result = async {
            let text =
                Zeroizing::new(secret.decrypt(askpass::IKnowWhatIAmDoingAndIHaveReadTheDocs)?);
            provider
                .write_credentials(&key, &host.user, text.as_bytes(), cx)
                .await
        }
        .await;
        let message = if result.is_err() {
            t("Cannot store system credentials")
        } else if !current_password_target(&host, cx)
            && provider.delete_credentials(&key, cx).await.is_err()
        {
            t("Remove the old credential from your system keychain")
        } else {
            return;
        };
        cx.update(|window, cx| {
            drop(window.prompt(
                PromptLevel::Warning,
                message,
                Some(&host.target()),
                &[t("OK")],
                cx,
            ));
        })
        .log_err();
    })
    .detach();
}

#[cfg(unix)]
async fn check_terminal_login(control: PathBuf, address: String) -> Result<()> {
    // The PTY exists before authentication. Only the private master can confirm this login.
    tokio::time::timeout(Duration::from_secs(30), async {
        while !tokio::fs::try_exists(&control).await? {
            tokio::time::sleep(Duration::from_millis(80)).await;
        }
        let status = Command::new(ssh_program()?)
            .args(["-F", "none", "-S"])
            .arg(control)
            .args(["-O", "check", "--", &address])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .status()
            .await?;
        ensure!(status.success(), "SSH session has ended");
        Ok(())
    })
    .await?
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
    tx: Option<async_channel::Sender<EncryptedPassword>>,
    _dismiss: Task<()>,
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
    pub(super) fn answer_password(
        &mut self,
        value: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<()> {
        let Authentication::Input { editor, .. } = &self.kind else {
            anyhow::bail!("Expected a password prompt");
        };
        ensure!(self.title == t("SSH password"));
        editor.update(cx, |editor, cx| editor.set_text(value, window, cx));
        self.submit(window, cx);
        Ok(())
    }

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
            tx.try_send(password).ok();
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
    prompt: &str,
    password_hint: Option<&'static str>,
    host: &Host,
    owner: &WeakEntity<Workspace>,
    tx: async_channel::Sender<EncryptedPassword>,
    window: &mut Window,
    cx: &mut App,
) {
    let Some(workspace) = owner.upgrade() else {
        return;
    };
    workspace.update(cx, |workspace, cx| {
        connection::show_challenge(
            workspace,
            host.id,
            window,
            cx,
            |window, cx: &mut Context<Challenge>| {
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
                        (
                            t("SSH password"),
                            t("Password"),
                            password_hint.map(str::to_owned),
                        )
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
                // A cancelled connection must dismiss only its own authentication dialog.
                let dismiss = cx.spawn({
                    let tx = tx.clone();
                    async move |this, cx| {
                        tx.closed().await;
                        if let Some(this) = this.upgrade() {
                            this.update(cx, |this, cx| {
                                if this.tx.is_some() {
                                    cx.emit(DismissEvent);
                                }
                            });
                        }
                    }
                });
                Challenge {
                    _dismiss: dismiss,
                    title,
                    target,
                    focus,
                    kind,
                    tx: Some(tx),
                }
            },
        )
    });
}

struct LoginPrompts {
    host: Host,
    owner: WeakEntity<Workspace>,
    login: Login,
    #[cfg(unix)]
    control: PathBuf,
    save: Rc<Cell<Option<EncryptedPassword>>>,
}

impl LoginPrompts {
    async fn run(
        self,
        mut receive: futures::channel::mpsc::UnboundedReceiver<(
            String,
            oneshot::Sender<EncryptedPassword>,
        )>,
        cx: &mut AsyncWindowContext,
    ) {
        let mut first = true;
        let mut used_saved = false;
        #[cfg(unix)]
        let mut check = futures::future::Fuse::<Task<Result<()>>>::terminated();
        loop {
            #[cfg(unix)]
            let next = futures::select_biased! {
                next = receive.next().fuse() => next,
                result = check => {
                    self.finish_terminal(result, cx);
                    break;
                }
            };
            #[cfg(not(unix))]
            let next = receive.next().await;
            let Some((frame, tx)) = next else { break };
            if tx.is_canceled() {
                continue;
            }
            // A subsequent challenge invalidates the previous candidate, including on password expiry.
            self.save.take();
            #[cfg(unix)]
            {
                check = futures::future::Fuse::terminated();
            }
            let Some(prompt) = decode_prompt(&frame) else {
                break;
            };
            let password = self.host.remember && direct_password(prompt, &self.host);
            // A new host-key challenge also consumes this process's one automatic attempt.
            let automatic = std::mem::take(&mut first) && password;
            if password && !current_password_target(&self.host, cx) {
                break;
            }
            let mut hint = None;
            if automatic {
                match read_password(&self.host, cx).await {
                    Ok(Some(secret)) => {
                        if !current_password_target(&self.host, cx) || tx.send(secret).is_err() {
                            break;
                        }
                        used_saved = true;
                        continue;
                    }
                    Ok(None) => {}
                    Err(_) => {
                        hint = Some(t("Could not read the saved password. Enter it to connect."))
                    }
                }
            } else if password && used_saved {
                hint = Some(t("Saved password rejected. Enter the current password."));
            }
            let (reply, answer) = async_channel::bounded(1);
            if cx
                .update(|window, cx| {
                    present(prompt, hint, &self.host, &self.owner, reply, window, cx)
                })
                .is_err()
            {
                break;
            }
            let Ok(secret) = answer.recv().await else {
                break;
            };
            if password
                && (self.login == Login::Sftp || (cfg!(unix) && self.login == Login::Terminal))
            {
                self.save.set(Some(secret.clone()));
                #[cfg(unix)]
                if self.login == Login::Terminal {
                    check = Tokio::spawn_result(
                        cx,
                        check_terminal_login(self.control.clone(), self.host.address.clone()),
                    )
                    .fuse();
                }
            }
            if tx.send(secret).is_err() {
                self.save.take();
                break;
            }
        }
    }

    #[cfg(unix)]
    fn finish_terminal(self, result: Result<()>, cx: &mut AsyncWindowContext) {
        let Some(secret) = self.save.take() else {
            return;
        };
        if result.is_ok() {
            save_password(self.host, secret, cx);
        } else {
            cx.update(|window, cx| {
                drop(window.prompt(
                    PromptLevel::Warning,
                    t("Could not confirm SSH login. Password not saved."),
                    Some(&self.host.target()),
                    &[t("OK")],
                    cx,
                ));
            })
            .log_err();
        }
    }
}

impl Session {
    #[cfg(all(test, target_os = "macos"))]
    pub(super) fn subsystem_fixture() -> Result<Self> {
        let directory = tempfile::tempdir()?;
        Ok(Self {
            authentication: None,
            pin: None,
            master: None,
            // No SSH master is running. The fixture can only use the connected SFTP pipe.
            control: directory.path().join("no-ssh-master"),
            _directory: directory,
            args: Vec::new(),
            env: Default::default(),
            save: Rc::new(Cell::new(None)),
        })
    }

    pub async fn prepare(
        host: &Host,
        owner: WeakEntity<Workspace>,
        login: Login,
        cx: &mut AsyncWindowContext,
    ) -> Result<Self> {
        let mut directory = tempfile::Builder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            directory.permissions(std::fs::Permissions::from_mode(0o700));
        }
        let directory = directory.prefix("luma-ssh-").tempdir()?;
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
        let mut args = host.base_args(&known, jump.then_some(config.as_path()))?;
        let (send, receive) = futures::channel::mpsc::unbounded();
        let save = Rc::new(Cell::new(None));
        let handler = LoginPrompts {
            host: host.clone(),
            owner,
            login,
            #[cfg(unix)]
            control: control.clone(),
            save: save.clone(),
        };
        let prompts = cx.spawn(async move |cx| handler.run(receive, cx).await);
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
        let profile = host.clone();
        let pinned = directory.path().join("trusted_host");
        let snapshot = pinned.clone();
        let pin = cx
            .background_executor()
            .spawn(async move {
                let Some((digest, key)) = ops::automation::verified_key(&profile)? else {
                    return anyhow::Ok(None);
                };
                std::fs::write(snapshot, key)?;
                Ok(Some(digest))
            })
            .await?;
        if pin.is_some() {
            args.insert(0, format!("-oUserKnownHostsFile={}", quoted_path(&pinned)?));
            args.insert(0, "-oGlobalKnownHostsFile=none".into());
            args.insert(0, "-oStrictHostKeyChecking=yes".into());
        }
        Ok(Self {
            pin,
            #[cfg(unix)]
            master: None,
            authentication: Some((proxy, prompts)),
            _directory: directory,
            control,
            args,
            env,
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
    fn authenticated(&mut self, host: &Host, cx: &mut AsyncWindowContext) {
        self.authentication.take();
        if let Some(secret) = self.save.take() {
            save_password(host.clone(), secret, cx);
        }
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
    pub fn command(&self, command: &str, #[cfg(windows)] session: &Session) -> Result<Command> {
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
            ensure!(
                self.session.pin.is_some() && self.session.pin == session.pin,
                "stale"
            );
            cmd.arg("-oStrictHostKeyChecking=yes")
                .args(&session.args)
                .envs(&session.env);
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
        self.start_connection(host, open, None, window, cx);
    }

    pub(super) fn start_connection(
        &mut self,
        host: Host,
        open: bool,
        request: Option<ops::ConnectionRequest>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let id = host.id;
        if self.pending.contains_key(&id)
            || self
                .links
                .get(&id)
                .is_some_and(|link| link.endpoint.active())
        {
            return;
        }
        self.revoke_agent(id, cx);
        self.links.remove(&id);
        self.status = Some((t("Connecting to SFTP…").to_owned(), Color::Muted));
        let key = host.session_id();
        let owner = self.workspace.clone();
        let task = cx.spawn_in(window, async move |this, cx| {
            let connect = async {
                let mut session = Session::prepare(&host, owner, Login::Sftp, cx).await?;
                if let Some(request) = &request {
                    ensure!(
                        this.read_with(cx, |panel, cx| request.current(panel, cx))?,
                        "SSH session has ended"
                    );
                }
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
                if session.pin.is_none() && host.auth != Auth::Alias {
                    let profile = host.clone();
                    session.pin = cx
                        .background_executor()
                        .spawn(async move { ops::automation::public_identity(&profile) })
                        .await?;
                }
                anyhow::Ok(Link {
                    endpoint,
                    configuration: host.session_id(),
                    host: bound,
                    session,
                    generation: Uuid::new_v4(),
                })
            };
            let result = if let Some(request) = &request {
                futures::select_biased! {
                    _ = request.cancelled().fuse() => Err(anyhow!("SSH session has ended")),
                    result = connect.fuse() => result,
                }
            } else {
                connect.await
            };
            this.update_in(cx, |this, window, cx| {
                this.pending.remove(&id);
                if request
                    .as_ref()
                    .is_some_and(|request| !request.current(this, cx))
                {
                    this.failed(
                        "The SSH connection or conversation changed. Reopen the menu.",
                        cx,
                    );
                    return;
                }
                if this
                    .host(id, cx)
                    .is_none_or(|h| h.session_id() != host.session_id())
                {
                    return;
                }
                match result {
                    Err(error) => {
                        this.failed(&error.to_string(), cx);
                        if request.is_some() {
                            drop(window.prompt(
                                PromptLevel::Warning,
                                t("Could not connect to SFTP. No Agent access was granted."),
                                Some(&format!("{}\n{}", host.target(), t(&error.to_string()))),
                                &[t("OK")],
                                cx,
                            ));
                        }
                    }
                    Ok(mut link) => {
                        link.session.authenticated(&host, &mut window.to_async(cx));
                        let endpoint = link.endpoint.clone();
                        let generation = link.generation;
                        this.links.insert(id, link);
                        this.queue
                            .update(cx, |queue, cx| queue.bind(endpoint.clone(), cx));
                        this.success(t("SFTP connected"), cx);
                        this.mark_recent(id, cx);
                        if request.is_some() {
                            this.grant_agent(endpoint.id(), endpoint.home().to_owned(), window, cx);
                        } else if open {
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
                                        panel.revoke_agent(id, cx);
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
                let session = Session::prepare(&host, owner, Login::ReuseOnly, cx).await?;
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

    #[gpui::test]
    async fn a_saved_password_is_used_once_per_login_and_cancel_dismisses_the_retry(
        cx: &mut gpui::TestAppContext,
    ) {
        let (workspace, _panel, registry, _temp, cx) = connection::test_server_panel(cx).await;
        let provider = std::sync::Arc::new(
            credentials_provider::test_support::FakeCredentialsProvider::default(),
        );
        let mut host = Host::parse("Bearer@dev.example").expect("valid host");
        host.auth = Auth::Password;
        host.remember = true;
        let key = host.credential_key();
        let value = Uuid::new_v4().to_string();
        provider
            .state
            .lock()
            .keys
            .insert(key.clone(), value.as_bytes().to_vec());
        registry.update(cx, |registry, _| registry.catalog.hosts.push(host.clone()));
        let (send, receive) = futures::channel::mpsc::unbounded();
        let handler = LoginPrompts {
            host,
            login: Login::Sftp,
            owner: workspace.downgrade(),
            #[cfg(unix)]
            control: PathBuf::new(),
            save: Default::default(),
        };
        let task = cx.update(|window, cx| {
            cx.set_global(zed_credentials_provider::ZedCredentialsProvider(
                provider.clone(),
            ));
            window.spawn(cx, async move |cx| handler.run(receive, cx).await)
        });
        let challenge = || {
            let (tx, answer) = oneshot::channel();
            send.unbounded_send(("Bearer@dev.example's password: \0".into(), tx))
                .expect("askpass");
            answer
        };
        let mut first = challenge();
        cx.run_until_parked();
        let secret = first.try_recv().expect("reply").expect("automatic login");
        let actual = Zeroizing::new(
            secret
                .decrypt(askpass::IKnowWhatIAmDoingAndIHaveReadTheDocs)
                .expect("reply"),
        );
        assert!(*actual == value);
        let mut retry = challenge();
        cx.run_until_parked();
        provider.assert_reads(&[&key]);
        assert!(retry.try_recv().expect("retry").is_none());
        assert!(workspace.read_with(cx, |workspace, cx| {
            workspace.active_modal::<Challenge>(cx).is_some()
        }));
        drop(task);
        cx.run_until_parked();
        assert!(retry.try_recv().is_err());
        assert!(workspace.read_with(cx, |workspace, cx| {
            workspace.active_modal::<Challenge>(cx).is_none()
        }));
    }

    #[gpui::test]
    async fn retiring_a_profile_during_a_keychain_write_removes_the_late_result(
        cx: &mut gpui::TestAppContext,
    ) {
        let (_, _, registry, _temp, cx) = connection::test_server_panel(cx).await;
        let provider = std::sync::Arc::new(
            credentials_provider::test_support::FakeCredentialsProvider::default(),
        );
        let mut host = Host::parse("Bearer@dev.example").expect("valid host");
        host.auth = Auth::Password;
        host.remember = true;
        let key = host.credential_key();
        let pending = provider.defer_next_mutation();
        registry.update(cx, |registry, _| registry.catalog.hosts.push(host.clone()));
        cx.update(|window, cx| {
            cx.set_global(zed_credentials_provider::ZedCredentialsProvider(
                provider.clone(),
            ));
            let secret = EncryptedPassword::try_from(Uuid::new_v4().to_string().as_str())
                .expect("test input");
            save_password(host.clone(), secret, &mut window.to_async(cx));
        });
        cx.run_until_parked();
        registry.update(cx, |registry, _| registry.catalog.hosts.clear());
        pending.send(()).expect("write started");
        cx.run_until_parked();
        assert!(!provider.state.lock().keys.contains_key(&key));
        let app = cx.cx.to_async();
        assert!(!current_password_target(&host, &app));
        provider
            .state
            .lock()
            .keys
            .insert(key, Uuid::new_v4().to_string().into_bytes());
        assert!(read_password(&host, &app).await.expect("read").is_some());
        host.user = "bearer".into();
        provider.state.lock().keys.insert(
            host.credential_key(),
            Uuid::new_v4().to_string().into_bytes(),
        );
        assert!(read_password(&host, &app).await.is_err());
    }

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
        host.address = "DEV.example".into();
        assert!(direct_password("demo@dev.example's password: ", &host));
        assert!(!direct_password("Demo@dev.example's password:", &host));
        assert!(!direct_password(
            "demo@dev.example's password:\nPassword:",
            &host
        ));
        host.address = "dev.example".into();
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

impl Session {
    pub(super) async fn connect_channels(
        host: &Host,
        owner: WeakEntity<Workspace>,
        expected: &str,
        cx: &mut AsyncWindowContext,
    ) -> Result<(Self, Option<Endpoint>)> {
        let mut session = Self::prepare(host, owner, Login::Sftp, cx).await?;
        if !expected.is_empty() {
            ensure!(session.pin.as_deref() == Some(expected), "stale");
            session
                .args
                .insert(0, "-oStrictHostKeyChecking=yes".to_owned());
            session
                .args
                .insert(0, "-oGlobalKnownHostsFile=none".to_owned());
        }
        let label = format!(
            "{} · {}{}",
            host.title(),
            host.target(),
            if host.production {
                format!(" · {}", t("Production"))
            } else {
                String::new()
            }
        );
        let key = host.session_id();
        #[cfg(unix)]
        let command = {
            // The master owns authentication, not the optional SFTP subsystem or a user's PTY.
            let mut master = Command::new(ssh_program()?);
            master
                .args([
                    "-N",
                    "-T",
                    "-oControlMaster=yes",
                    "-oControlPersist=no",
                    "-S",
                ])
                .arg(&session.control)
                .args(&session.args)
                .envs(&session.env)
                .args(["-oClearAllForwardings=yes", "--", &host.address])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .kill_on_drop(true);
            let control = session.control.clone();
            let address = host.address.clone();
            session.master=Some(Tokio::spawn_result(cx,async move {
                let mut child=master.spawn()?;
                tokio::select! {
                    result=check_terminal_login(control,address)=>result?,
                    result=child.wait()=>{result?; anyhow::bail!("SSH authentication failed. Check the host key and account.")}
                }
                anyhow::Ok(child)
            }).await?);
            let mut command = Command::new(ssh_program()?);
            command.args(session.mux_args()?).args([
                "-oClearAllForwardings=yes",
                "-T",
                "-s",
                "--",
                &host.address,
                "sftp",
            ]);
            command
        };
        #[cfg(windows)]
        let command = session.sftp_command(host)?;
        let endpoint = Tokio::spawn_result(cx, async move {
            tokio::time::timeout(
                Duration::from_secs(20),
                Endpoint::connect(command, key, label),
            )
            .await?
        })
        .await;
        #[cfg(unix)]
        let endpoint = match endpoint {
            Ok(endpoint) => Some(endpoint),
            Err(_) if session.control.exists() => None,
            Err(error) => return Err(error),
        };
        #[cfg(windows)]
        let endpoint = match endpoint {
            Ok(endpoint) => Some(endpoint),
            Err(_) if !expected.is_empty() => {
                let mut probe = Command::new(ssh_program()?);
                probe
                    .args(&session.args)
                    .envs(&session.env)
                    .args([
                        "-oClearAllForwardings=yes",
                        "-T",
                        "--",
                        &host.address,
                        "true",
                    ])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .kill_on_drop(true);
                let status = Tokio::spawn_result(cx, async move {
                    Ok(tokio::time::timeout(Duration::from_secs(20), probe.status()).await??)
                })
                .await?;
                ensure!(
                    status.success(),
                    "SSH authentication failed. Check the host key and account."
                );
                None
            }
            Err(error) => return Err(error),
        };
        let profile = host.clone();
        let after = cx
            .background_executor()
            .spawn(async move { ops::automation::public_identity(&profile) })
            .await?
            .context("stale")?;
        ensure!(
            session.pin.as_ref().is_none_or(|pin| pin == &after),
            "stale"
        );
        session.pin = Some(after);
        session.authenticated(host, cx);
        Ok((session, endpoint))
    }

    #[cfg(unix)]
    pub(super) fn diagnostic_command(&self, host: &Host, script: &str) -> Result<Command> {
        let mut command = Command::new(ssh_program()?);
        command
            .args(self.mux_args()?)
            .args([
                "-T",
                "-oClearAllForwardings=yes",
                "--",
                &host.address,
                script,
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        Ok(command)
    }
}
