use super::{Authority, Identity, Trust, definition, validate};
use crate::NativeProvider;
use anyhow::{Context as _, Result, ensure};
use futures::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, io::BufReader};
use gpui::{App, Entity, PromptButton, PromptLevel, Task, Window};
use project::Project;
use serde_json::{Value, json};
use smol::net::unix::{UnixListener, UnixStream};
use std::{
    os::fd::AsRawFd as _,
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};
use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};
use util::ResultExt as _;
use util::path_list::PathList;
use uuid::Uuid;

const RELAY: &str = "/usr/bin/nc";

pub struct TerminalPairing {
    provider: NativeProvider,
    open_code_session: Option<String>,
    directory: tempfile::TempDir,
    listener: UnixListener,
    executable: PathBuf,
    session: Uuid,
}

impl TerminalPairing {
    pub fn available() -> bool {
        Path::new(RELAY).is_file()
    }

    pub fn prepare(command: &mut Command) -> Result<Self> {
        Self::for_provider(NativeProvider::Claude, command)
    }

    pub fn for_provider(provider: NativeProvider, command: &mut Command) -> Result<Self> {
        ensure!(Self::available(), "Local MCP transport unavailable");
        let executable = Path::new(command.get_program()).canonicalize()?;
        let root = command.get_current_dir().context("Missing project")?;
        let directory = tempfile::Builder::new().prefix("luma-").tempdir()?;
        ensure!(
            !directory.path().canonicalize()?.starts_with(root),
            "Pairing must be outside the project"
        );
        let socket = directory.path().join("ide");
        let listener = UnixListener::bind(&socket)?;
        let session = Uuid::new_v4();
        let open_code_session = match provider {
            NativeProvider::Claude => {
                let config = json!({"mcpServers":{"luma":{"type":"stdio","command":RELAY,"args":["-U",socket]}}});
                command.args([
                    "--session-id",
                    &session.to_string(),
                    "--mcp-config",
                    &config.to_string(),
                ]);
                None
            }
            NativeProvider::OpenCode => {
                ensure!(
                    std::env::var_os("OPENCODE_CONFIG_CONTENT")
                        .is_none_or(|value| value.is_empty())
                        && !command
                            .get_envs()
                            .any(|(name, value)| name == "OPENCODE_CONFIG_CONTENT"
                                && value.is_some()),
                    ui::t(
                        "OpenCode configuration is already set. Start an unpaired terminal to keep it."
                    )
                );
                let id = format!("ses_{}", session.simple());
                let server = format!(
                    "luma{}",
                    session
                        .simple()
                        .to_string()
                        .chars()
                        .take(12)
                        .collect::<String>()
                );
                // The overlay belongs to this PTY and must never reach a shared background service.
                let config = json!({"mcp":{"servers":{(server):{
                    "type":"local","command":[RELAY,"-U",socket],"codemode":false,
                    "protocol":"legacy","pool":false,"timeout":{"execution":95000}
                }}}});
                command
                    .args(["--standalone", "--session", &id])
                    .env("OPENCODE_CONFIG_CONTENT", config.to_string());
                Some(id)
            }
            _ => anyhow::bail!("Unsupported terminal pairing"),
        };
        Ok(Self {
            provider,
            open_code_session,
            directory,
            listener,
            executable,
            session,
        })
    }

    pub fn label(&self) -> String {
        self.session.simple().to_string().chars().take(8).collect()
    }

    pub fn start(
        self,
        project: &Entity<Project>,
        root: &Path,
        terminal: &Entity<terminal::Terminal>,
        window: &mut Window,
        cx: &mut App,
        ended: impl FnOnce(&mut App) + 'static,
    ) -> Result<Task<()>> {
        let trust = Trust::new(project, &PathList::new(&[root]), cx)?;
        let revoked = trust.revoked.clone();
        let parent = terminal
            .read(cx)
            .pid_getter()
            .context("Missing terminal process")?
            .fallback_pid();
        let authority = Authority {
            identity: Identity::Terminal,
            ..Authority::new(self.session)
        };
        let label = format!(
            "{} · {}\n{}",
            self.provider.brand(),
            self.label(),
            root.display()
        );
        let prompt = if self.provider == NativeProvider::OpenCode {
            ui::t("Share the indexed file count with OpenCode Terminal?")
        } else {
            ui::t("Share the indexed file count with Claude Terminal?")
        };
        let scope = self.open_code_session.clone();
        let standalone = scope.is_some();
        let executable = self.executable.clone();
        Ok(window.spawn(cx, async move |cx| {
            let serving = async {
                let stream = self.connect(parent).await?;
                let peer = peer_pid(&stream)?;
                serve_scoped(stream, scope.as_deref(), async || {
                    let expected = executable.clone();
                    smol::unblock(move || verify_peer(peer, parent, &expected, standalone)).await?;
                    let permit = authority.issue().context("Pairing revoked")?;
                    let approval = cx.update(|window, cx| {
                        trust.check(cx)?;
                        anyhow::Ok(window.prompt(
                            PromptLevel::Warning,
                            prompt,
                            Some(&label),
                            &[
                                PromptButton::cancel(ui::t("Deny")),
                                PromptButton::new(ui::t("Allow once")),
                            ],
                            cx,
                        ))
                    })??;
                    ensure!(matches!(approval.await, Ok(1)), "Denied");
                    let expected = executable.clone();
                    smol::unblock(move || verify_peer(peer, parent, &expected, standalone)).await?;
                    cx.update(|_, cx| permit.read(&trust, cx))?
                })
                .await
            };
            if smol::future::or(
                async {
                    revoked.recv().await.ok();
                    Ok(())
                },
                serving,
            )
            .await
            .is_err()
            {
                log::warn!("Terminal pairing closed without completing");
            }
            authority.revoke();
            cx.update(|_, cx| ended(cx)).log_err();
        }))
    }

    async fn connect(self, parent: Pid) -> Result<UnixStream> {
        let stream = smol::future::or(async { Ok(self.listener.accept().await?.0) }, async {
            smol::Timer::after(Duration::from_secs(60)).await;
            anyhow::bail!("Terminal pairing expired")
        })
        .await?;
        // The socket path identifies a listener, not its client. Check the OS
        // peer and its parent before reading even the initialize frame.
        let peer = peer_pid(&stream)?;
        let standalone = self.open_code_session.is_some();
        smol::unblock(move || verify_peer(peer, parent, &self.executable, standalone)).await?;
        self.directory.close()?;
        Ok(stream)
    }
}

fn peer_pid(stream: &UnixStream) -> Result<Pid> {
    #[cfg(target_os = "macos")]
    let (level, option, mut value) = (libc::SOL_LOCAL, libc::LOCAL_PEERPID, 0 as libc::pid_t);
    #[cfg(target_os = "linux")]
    let (level, option, mut value) = (
        libc::SOL_SOCKET,
        libc::SO_PEERCRED,
        libc::ucred {
            pid: 0,
            uid: 0,
            gid: 0,
        },
    );
    let expected = std::mem::size_of_val(&value) as libc::socklen_t;
    let mut size = expected;
    // SAFETY: value has the platform-specific socket option's type and the
    // kernel may write at most its size while the borrowed stream stays open.
    let status = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            level,
            option,
            std::ptr::addr_of_mut!(value).cast(),
            &mut size,
        )
    };
    ensure!(
        status == 0 && size == expected,
        "Cannot identify local MCP client"
    );
    #[cfg(target_os = "linux")]
    let value = value.pid;
    ensure!(value > 0, "Missing peer");
    Ok(Pid::from_u32(value as u32))
}

fn verify_peer(peer: Pid, parent: Pid, executable: &Path, standalone: bool) -> Result<()> {
    let mut system = System::new();
    system.refresh_processes_specifics(
        ProcessesToUpdate::Some(&[parent, peer]),
        true,
        ProcessRefreshKind::nothing()
            .with_exe(UpdateKind::Always)
            .without_tasks(),
    );
    let relay = system.process(peer).context("Relay unavailable")?;
    ensure!(
        relay.exe() == Some(Path::new(RELAY))
            && system.process(parent).and_then(|process| process.exe()) == Some(executable),
        "MCP client belongs to another terminal"
    );
    let owner = relay.parent().context("Missing MCP owner")?;
    if owner != parent {
        // Standalone OpenCode runs its private server as a direct child.
        // Neither a shared daemon nor a different CLI is an eligible parent.
        ensure!(standalone, "Unexpected MCP process");
        system.refresh_processes_specifics(
            ProcessesToUpdate::Some(&[owner]),
            true,
            ProcessRefreshKind::nothing()
                .with_exe(UpdateKind::Always)
                .without_tasks(),
        );
        let service = system.process(owner).context("Local server exited")?;
        ensure!(
            service.parent() == Some(parent) && service.exe() == Some(executable),
            "MCP client belongs to a different server"
        );
    }
    Ok(())
}

#[cfg(test)]
async fn serve(stream: UnixStream, read: impl AsyncFnMut() -> Result<usize>) -> Result<()> {
    serve_scoped(stream, None, read).await
}

async fn serve_scoped(
    stream: UnixStream,
    session: Option<&str>,
    mut read: impl AsyncFnMut() -> Result<usize>,
) -> Result<()> {
    let (reader, mut writer) = stream.split();
    let mut reader = BufReader::new(reader);
    let mut initialized = false;
    let mut seen = std::collections::HashSet::new();
    loop {
        let mut line = Vec::new();
        if (&mut reader)
            .take(65537)
            .read_until(b'\n', &mut line)
            .await?
            == 0
        {
            return Ok(());
        }
        ensure!(
            line.len() <= 65536 && line.last() == Some(&b'\n'),
            "Invalid MCP frame"
        );
        let frame: Value = serde_json::from_slice(&line)?;
        ensure!(frame["jsonrpc"] == "2.0", "Invalid MCP protocol");
        let id = &frame["id"];
        let method = frame["method"].as_str().context("Missing method")?;
        if frame.get("id").is_none() && method.starts_with("notifications/") {
            continue;
        }
        ensure!(
            id.is_i64() || id.as_str().is_some_and(|text| text.len() <= 256),
            "Invalid request"
        );
        let params = &frame["params"];
        let result = match method {
            "initialize" if !initialized => {
                let version = match params["protocolVersion"].as_str() {
                    Some("2025-06-18") => "2025-06-18",
                    _ => "2025-11-25",
                };
                initialized = true;
                json!({"protocolVersion":version,"capabilities":{"tools":{}},"serverInfo":{"name":"luma","version":"1"}})
            }
            "tools/list" if initialized => {
                let schema = definition();
                let tool = json!({"name":schema["name"],"description":schema["description"],"inputSchema":schema["inputSchema"],"outputSchema":schema["outputSchema"]});
                json!({"tools":[tool]})
            }
            "tools/call" if initialized => {
                let request = json!({"tool":params["name"],"arguments":params["arguments"],"callId":id.to_string()});
                let answer = if session.is_none_or(|expected| {
                    params["_meta"]["ai.opencode/sessionID"].as_str() == Some(expected)
                }) && validate(&request).is_ok()
                    && seen.len() < 256
                    && seen.insert(id.clone())
                {
                    // Stop on disconnect, cancellation or pipelining. A late
                    // answer cannot be reused on the next invocation.
                    smol::future::or(
                        async {
                            let mut probe = [0];
                            reader.read(&mut probe).await?;
                            anyhow::bail!("Terminal request withdrawn")
                        },
                        async { Ok(read().await.ok()) },
                    )
                    .await?
                } else {
                    None
                };
                if let Some(files) = answer {
                    let value = json!({"version":1,"indexedFiles":files});
                    json!({"content":[{"type":"text","text":value.to_string()}],"structuredContent":value})
                } else {
                    json!({"isError":true,"content":[{"type":"text","text":"IDE read denied"}]})
                }
            }
            "ping" => json!({}),
            _ => {
                let error = json!({"jsonrpc":"2.0","id":id,"error":{"code":-32601,"message":"Method unavailable"}});
                writer.write_all(format!("{error}\n").as_bytes()).await?;
                continue;
            }
        };
        let response = json!({"jsonrpc":"2.0","id":id,"result":result});
        writer.write_all(format!("{response}\n").as_bytes()).await?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn queued_cancellation_precedes_a_ready_terminal_read() -> Result<()> {
        smol::block_on(async {
            let (server, mut client) = UnixStream::pair()?;
            let reads = Cell::new(0);
            let mut lines = String::new();
            for request in [
                json!({"jsonrpc":"2.0","id":1,"method":"initialize"}),
                json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"luma_project_overview_v1","arguments":{}}}),
                json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":2}}),
            ] {
                lines.push_str(&format!("{request}\n"));
            }
            client.write_all(lines.as_bytes()).await?;
            let result = serve(server, async || {
                reads.set(reads.get() + 1);
                Ok(1)
            })
            .await;
            assert!(result.is_err());
            assert_eq!(reads.get(), 0);
            Ok(())
        })
    }

    #[test]
    fn terminal_does_not_share_authority_or_repeat_approved_requests() -> Result<()> {
        smol::block_on(async {
            let (server, client) = UnixStream::pair()?;
            let reads = Cell::new(0);
            let server = serve(server, async || {
                reads.set(reads.get() + 1);
                Ok(7)
            });
            let client = async {
                let mut client = BufReader::new(client);
                for (id, method, args) in [
                    (1, "initialize", json!({})),
                    (2, "tools/list", json!({})),
                    (3, "tools/call", json!({"root":"elsewhere"})),
                    (4, "tools/call", json!({})),
                    (4, "tools/call", json!({})),
                ] {
                    let request = json!({"jsonrpc":"2.0","id":id,"method":method,"params":{"name":"luma_project_overview_v1","arguments":args}});
                    let previous = reads.get();
                    client
                        .get_mut()
                        .write_all(format!("{request}\n").as_bytes())
                        .await?;
                    let mut line = String::new();
                    client.read_line(&mut line).await?;
                    let frame: Value = serde_json::from_str(&line)?;
                    assert_eq!(frame["id"], id);
                    if method == "tools/call" {
                        if id == 4 && previous == 0 {
                            assert_eq!(frame["result"]["structuredContent"]["indexedFiles"], 7);
                        } else {
                            assert_eq!(frame["result"]["isError"], true);
                        }
                    } else {
                        assert_eq!(reads.get(), 0);
                    }
                }
                drop(client);
                anyhow::Ok(())
            };
            futures::try_join!(server, client)?;
            assert_eq!(reads.get(), 1);
            Ok(())
        })
    }

    #[cfg(all(feature = "e2e", target_os = "macos"))]
    #[test]
    #[ignore = "uses the installed Claude CLI with a sandboxed local Messages service"]
    fn real_claude_terminal_binds_only_its_own_mcp_process() -> Result<()> {
        exercise_paired_cli(NativeProvider::Claude)
    }

    #[cfg(all(feature = "e2e", target_os = "macos"))]
    #[test]
    #[ignore = "requires the installed OpenCode 2 CLI and a loopback test server"]
    fn real_open_code_terminal_uses_its_own_session() -> Result<()> {
        exercise_paired_cli(NativeProvider::OpenCode)
    }

    #[cfg(all(feature = "e2e", target_os = "macos"))]
    fn exercise_paired_cli(provider: NativeProvider) -> Result<()> {
        use std::process::Stdio;
        let open_code = provider == NativeProvider::OpenCode;
        smol::block_on(smol::future::or(
            async {
                let directory = tempfile::tempdir()?;
                let root = directory.path().canonicalize()?;
                let project = root.join("orders");
                std::fs::create_dir(&project)?;
                let binary = if open_code {
                    PathBuf::from(
                        std::env::var_os("LUMA_TEST_OPENCODE_EXECUTABLE").context("Missing CLI")?,
                    )
                } else {
                    which::which("claude")?
                }
                .canonicalize()?;
                let node = which::which("node")?.canonicalize()?;
                let mut cli = Command::new(&binary);
                cli.current_dir(&project);
                let pairing = TerminalPairing::for_provider(provider, &mut cli)?;
                let scope = pairing.open_code_session.clone();
                let socket = pairing.directory.path().canonicalize()?.join("ide");
                let policy = format!(
                    r#"(version 1)
                (allow default)
                (deny network-outbound network-inbound)
                (allow network-outbound (remote ip "localhost:*") (remote unix-socket (literal {})))
                (allow network-inbound (local ip "localhost:*"))
                (deny file-read* file-write* (subpath "/Users"))
                (allow file-read-metadata (subpath "/Users"))
                (allow file-read* (literal {}) (literal {}) (subpath {}))
                (deny file-write*)
                (allow file-write* (subpath {}) (literal "/dev/null"))"#,
                    json!(socket),
                    json!(binary),
                    json!(node),
                    json!(root),
                    json!(root)
                );
                let local = || {
                    let mut command = smol::process::Command::new("/usr/bin/sandbox-exec");
                    command
                        .env_clear()
                        .env("HOME", &root)
                        .env("TMPDIR", &root)
                        .env("PATH", "/usr/bin:/bin")
                        .args(["-p", &policy])
                        .current_dir(&project)
                        .kill_on_drop(true)
                        .stdin(Stdio::null())
                        .stdout(Stdio::piped())
                        .stderr(Stdio::null());
                    command
                };
                let messages = root.join("messages.mjs");
                let source = if open_code {
                    include_str!("../fixtures/opencode-chat.mjs")
                } else {
                    include_str!("../fixtures/claude-messages.mjs")
                };
                std::fs::write(&messages, source)?;
                let mut server = local().arg(&node).arg(&messages).arg("port").spawn()?;
                let mut port = String::new();
                BufReader::new(server.stdout.take().context("Missing endpoint")?)
                    .read_line(&mut port)
                    .await?;
                let port = port.trim().parse::<u16>()?;
                let process = if open_code {
                    let overlay = cli
                        .get_envs()
                        .find(|(key, _)| *key == "OPENCODE_CONFIG_CONTENT")
                        .and_then(|(_, value)| value)
                        .context("Missing terminal configuration")?;
                    let mut config: Value = serde_json::from_str(
                        overlay.to_str().context("Invalid terminal configuration")?,
                    )?;
                    config["enabled_providers"] = json!(["fixture"]);
                    config["model"] = json!("fixture/test");
                    config["provider"] = json!({"fixture":{"name":"Fixture","npm":"@ai-sdk/openai-compatible",
                        "options":{"baseURL":format!("http://127.0.0.1:{port}/v1"),"apiKey":"fixture"},
                        "models":{"test":{"name":"Test"}}}});
                    local()
                        .arg(&binary)
                        .arg("run")
                        .args(cli.get_args())
                        .args(["--format", "json", "fixture"])
                        .env("OPENCODE_CONFIG_CONTENT", config.to_string())
                        .env("OPENCODE_TEST_HOME", &root)
                        .env("OPENCODE_DISABLE_PROJECT_CONFIG", "1")
                        .env("OPENCODE_DISABLE_FILEWATCHER", "1")
                        .env("OPENCODE_DISABLE_MODELS_FETCH", "1")
                        .env("OPENCODE_DISABLE_AUTOUPDATE", "1")
                        .env("OPENCODE_DISABLE_CLAUDE_CODE", "1")
                        .spawn()?
                } else {
                    local()
                        .arg(&binary)
                        .args(cli.get_args())
                        .args([
                            "--strict-mcp-config",
                            "--output-format",
                            "json",
                            "--allowedTools",
                            "mcp__luma__luma_project_overview_v1",
                            "-p",
                            "--",
                            "use the fixture tool",
                        ])
                        .env("CLAUDE_CONFIG_DIR", root.join("config"))
                        .env("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "1")
                        .env("ANTHROPIC_BASE_URL", format!("http://127.0.0.1:{port}"))
                        .env("ANTHROPIC_API_KEY", "synthetic-fixture-value")
                        .spawn()?
                };
                let id = Pid::from_u32(process.id());
                let reads = Cell::new(0);
                let drive = async {
                    let stream = pairing.connect(id).await?;
                    ensure!(!socket.exists(), "Pairing listener was not retired");
                    serve_scoped(stream, scope.as_deref(), async || {
                        reads.set(reads.get() + 1);
                        Ok(3)
                    })
                    .await
                };
                let (_, output) =
                    futures::try_join!(drive, async { anyhow::Ok(process.output().await?) })?;
                ensure!(output.status.success(), "Native CLI failed");
                if open_code {
                    let mut confirmed = false;
                    for line in std::str::from_utf8(&output.stdout)?.lines() {
                        let frame: Value = serde_json::from_str(line)?;
                        if frame.to_string().contains("count received") {
                            confirmed = true;
                        }
                    }
                    ensure!(
                        confirmed && reads.get() == 1,
                        "OpenCode did not confirm MCP read"
                    );
                } else {
                    let receipt: Value = serde_json::from_slice(&output.stdout)?;
                    ensure!(
                        receipt["result"] == "count received" && reads.get() == 1,
                        "MCP read was not confirmed"
                    );
                }
                server.kill()?;
                server.status().await?;
                Ok(())
            },
            async {
                crate::native::tests::executor()
                    .timer(Duration::from_secs(35))
                    .await;
                anyhow::bail!("CLI pairing timed out")
            },
        ))
    }
}
