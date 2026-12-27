use super::{Authority, Identity, Trust};
use crate::NativeProvider;
use anyhow::{Context as _, Result, ensure};
#[cfg(test)]
use futures::{AsyncBufReadExt as _, AsyncWriteExt as _, io::BufReader};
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
    scope: TerminalScope,
    directory: tempfile::TempDir,
    listener: UnixListener,
    executable: PathBuf,
    root: PathBuf,
    session: Uuid,
}

#[derive(Clone)]
enum TerminalScope {
    Claude,
    OpenCode(String),
    Codex(Option<Uuid>),
}

impl TerminalScope {
    fn accepts(&mut self, metadata: &Value) -> bool {
        match self {
            Self::Claude => true,
            Self::OpenCode(session) => {
                metadata["ai.opencode/sessionID"].as_str() == Some(session.as_str())
            }
            Self::Codex(bound) => {
                // Codex allocates the thread on launch. Only the first root
                // thread of this private CLI may bind this one-shot socket.
                let Some(thread) = metadata["threadId"].as_str() else {
                    return false;
                };
                let Ok(id) = Uuid::parse_str(thread) else {
                    return false;
                };
                let turn = &metadata["x-codex-turn-metadata"];
                if id.is_nil()
                    || metadata["sessionId"] != thread
                    || turn["thread_source"] != "user"
                    || turn["session_id"] != thread
                    || turn["thread_id"] != thread
                {
                    return false;
                }
                *bound.get_or_insert(id) == id
            }
        }
    }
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
        let root = command
            .get_current_dir()
            .context("Missing project")?
            .canonicalize()?;
        ensure!(
            command.get_args().len() == 0 && !executable.starts_with(&root),
            "Pairing requires a fresh local CLI outside the project"
        );
        let directory = tempfile::Builder::new().prefix("luma-").tempdir()?;
        ensure!(
            !directory.path().canonicalize()?.starts_with(&root),
            "Pairing must be outside the project"
        );
        let socket = directory.path().join("ide");
        let listener = UnixListener::bind(&socket)?;
        let session = Uuid::new_v4();
        let scope = match provider {
            NativeProvider::Codex => {
                let name = format!("mcp_servers.luma{}", session.simple());
                let socket = socket.to_str().context("Invalid local transport path")?;
                command
                    .arg("--no-daemon")
                    .arg("-c")
                    .arg(format!("{name}.command={}", json!(RELAY)))
                    .arg("-c")
                    .arg(format!("{name}.args={}", json!(["-U", socket])))
                    .arg("-c")
                    .arg(format!("{name}.tool_timeout_sec=95"));
                TerminalScope::Codex(None)
            }
            NativeProvider::Claude => {
                let config = json!({"mcpServers":{"luma":{"type":"stdio","command":RELAY,"args":["-U",socket]}}});
                command.args([
                    "--session-id",
                    &session.to_string(),
                    "--mcp-config",
                    &config.to_string(),
                ]);
                TerminalScope::Claude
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
                TerminalScope::OpenCode(id)
            }
        };
        Ok(Self {
            provider,
            scope,
            directory,
            listener,
            executable,
            root,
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
        ensure!(super::allowed(project, cx), "Project access was revoked");
        let trust = Trust::new(project, &PathList::new(&[root]), cx)?;
        let project = project.downgrade();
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
        let prompt = match self.provider {
            NativeProvider::Codex => ui::t("Share the indexed file count with Codex Terminal?"),
            NativeProvider::Claude => ui::t("Share the indexed file count with Claude Terminal?"),
            NativeProvider::OpenCode => {
                ui::t("Share the indexed file count with OpenCode Terminal?")
            }
        };
        let scope = self.scope.clone();
        let standalone = self.provider == NativeProvider::OpenCode;
        let executable = self.executable.clone();
        let folder = self.root.clone();
        let executor = cx.background_executor().clone();
        Ok(window.spawn(cx, async move |cx| {
            let serving = async {
                let stream = self.connect(parent, &executor).await?;
                let peer = peer_pid(&stream)?;
                let verify = || {
                    let expected = executable.clone();
                    let root = folder.clone();
                    smol::unblock(move || verify_peer(peer, parent, &expected, &root, standalone))
                };
                serve_scoped(stream, scope, &executor, async || {
                    verify().await?;
                    let permit = authority.issue().context("Pairing revoked")?;
                    let approval = cx.update(|window, cx| {
                        ensure!(
                            project
                                .upgrade()
                                .is_some_and(|project| super::allowed(&project, cx)),
                            "Project access was revoked"
                        );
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
                    verify().await?;
                    cx.update(|_, cx| {
                        ensure!(
                            project
                                .upgrade()
                                .is_some_and(|project| super::allowed(&project, cx)),
                            "Project access was revoked"
                        );
                        permit.read(&trust, cx)
                    })?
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

    async fn connect(self, parent: Pid, executor: &gpui::BackgroundExecutor) -> Result<UnixStream> {
        let stream = smol::future::or(async { Ok(self.listener.accept().await?.0) }, async {
            executor.timer(Duration::from_secs(60)).await;
            anyhow::bail!("Terminal pairing expired")
        })
        .await?;
        // The socket path identifies a listener, not its client. Check the OS
        // peer and its parent before reading even the initialize frame.
        let peer = peer_pid(&stream)?;
        let standalone = self.provider == NativeProvider::OpenCode;
        smol::unblock(move || verify_peer(peer, parent, &self.executable, &self.root, standalone))
            .await?;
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

fn verify_peer(
    peer: Pid,
    parent: Pid,
    executable: &Path,
    root: &Path,
    standalone: bool,
) -> Result<()> {
    let mut system = System::new();
    system.refresh_processes_specifics(
        ProcessesToUpdate::Some(&[parent, peer]),
        true,
        ProcessRefreshKind::nothing()
            .with_exe(UpdateKind::Always)
            .with_cwd(UpdateKind::Always)
            .without_tasks(),
    );
    let relay = system.process(peer).context("Relay unavailable")?;
    let cli = system.process(parent).context("CLI unavailable")?;
    ensure!(
        relay.exe() == Some(Path::new(RELAY).canonicalize()?.as_path())
            && cli.exe() == Some(executable)
            && cli.cwd() == Some(root),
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
    serve_scoped(
        stream,
        TerminalScope::Claude,
        &crate::native::tests::executor(),
        read,
    )
    .await
}

async fn serve_scoped(
    stream: UnixStream,
    mut scope: TerminalScope,
    executor: &gpui::BackgroundExecutor,
    mut read: impl AsyncFnMut() -> Result<usize>,
) -> Result<()> {
    super::serve_mcp(
        executor,
        stream,
        || {},
        false,
        async |metadata: &Value, _| {
            ensure!(scope.accepts(metadata), "Terminal session changed");
            let files = read().await?;
            Ok(json!({"version":1,"indexedFiles":files}))
        },
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn codex_pairing_binds_one_root_and_refuses_inconsistent_or_child_metadata() {
        let session = Uuid::new_v4();
        let other = Uuid::new_v4();
        let metadata = |thread: Uuid| {
            json!({
                "threadId":thread, "sessionId":thread,
                "x-codex-turn-metadata":{"thread_source":"user","thread_id":thread,"session_id":thread}
            })
        };
        let mut scope = TerminalScope::Codex(None);
        assert!(!scope.accepts(&Value::Null));
        for (field, value) in [
            ("session_id", json!(other)),
            ("thread_id", json!(other)),
            ("thread_source", json!("subagent")),
        ] {
            let mut child = metadata(session);
            child["x-codex-turn-metadata"][field] = value;
            assert!(!scope.accepts(&child));
        }
        assert!(scope.accepts(&metadata(session)));
        assert!(!scope.accepts(&metadata(other)));
        assert!(scope.accepts(&metadata(session)));
        assert!(TerminalScope::Codex(None).accepts(&metadata(other)));
        let mut scope = TerminalScope::OpenCode("bound".into());
        assert!(!scope.accepts(&metadata(session)));
        assert!(scope.accepts(&json!({"ai.opencode/sessionID":"bound"})));
        assert!(!scope.accepts(&json!({"ai.opencode/sessionID":"other"})));
    }

    #[test]
    fn codex_terminal_pairing_is_local_and_uses_separate_arguments() -> Result<()> {
        let project = tempfile::tempdir()?;
        let mut command = Command::new(std::env::current_exe()?);
        command.current_dir(project.path());
        if !TerminalPairing::available() {
            assert!(TerminalPairing::for_provider(NativeProvider::Codex, &mut command).is_err());
            assert_eq!(command.get_args().len(), 0);
            return Ok(());
        }
        let pairing = TerminalPairing::for_provider(NativeProvider::Codex, &mut command)?;
        let arguments: Vec<_> = command.get_args().filter_map(|arg| arg.to_str()).collect();
        assert_eq!(arguments.first().copied(), Some("--no-daemon"));
        let name = format!("mcp_servers.luma{}", pairing.session.simple());
        let socket = pairing.directory.path().join("ide");
        assert_eq!(
            arguments,
            vec![
                "--no-daemon",
                "-c",
                &format!("{name}.command=\"/usr/bin/nc\""),
                "-c",
                &format!("{name}.args={}", json!(["-U", socket])),
                "-c",
                &format!("{name}.tool_timeout_sec=95"),
            ]
        );
        assert!(command.get_envs().next().is_none());
        assert!(socket.exists());
        assert!(TerminalPairing::for_provider(NativeProvider::Codex, &mut command).is_err());
        drop(pairing);
        assert!(!socket.exists());
        Ok(())
    }

    #[test]
    fn bad_mcp_frames_never_open_an_approval() -> Result<()> {
        smol::block_on(async {
            for frame in [b"invalid\n".to_vec(), b"{}\n".to_vec(), vec![b'x'; 65_537]] {
                let (server, mut client) = UnixStream::pair()?;
                let (reply, write) = futures::join!(
                    serve(server, async || panic!("unexpected approval")),
                    async { client.write_all(&frame).await }
                );
                assert!(reply.is_err());
                write?;
            }
            Ok(())
        })
    }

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
                ensure!(reads.get() != 2, "Declined this request");
                Ok(7)
            });
            let client = async {
                let mut client = BufReader::new(client);
                for (id, method, args) in [
                    (1, "initialize", json!({})),
                    (2, "tools/list", json!({})),
                    (3, "tools/call", json!({"root":"elsewhere"})),
                    (3, "tools/call", json!({})),
                    (4, "tools/call", json!({})),
                    (4, "tools/call", json!({})),
                    (5, "tools/call", json!({})),
                    (5, "tools/call", json!({})),
                    (6, "tools/call", json!({})),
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
                        if (id == 4 && previous == 0) || (id == 6 && previous == 2) {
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
            assert_eq!(reads.get(), 3);
            Ok(())
        })
    }

    #[cfg(all(feature = "e2e", target_os = "macos"))]
    #[test]
    #[ignore = "uses the installed Codex CLI with a sandboxed local Responses service"]
    fn real_codex_terminal_uses_one_local_mcp_session() -> Result<()> {
        exercise_paired_cli(NativeProvider::Codex)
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
    const CODEX_MODEL: &str = r#"
        import { createServer } from "node:http";
        const server = createServer(async (request, response) => {
            if (request.url !== "/v1/responses" || request.headers.authorization) {
                return response.writeHead(404).end();
            }
            const chunks = [];
            for await (const chunk of request) chunks.push(chunk);
            const { tools, input } = JSON.parse(Buffer.concat(chunks));
            const name = "luma_project_overview_v1";
            const namespace = tools.find(tool => tool.type === "namespace" && tool.name.startsWith("mcp__luma"))?.name;
            const received = JSON.stringify(input).includes("indexedFiles");
            const item = JSON.stringify(input).includes("call_project")
                ? {type:"message",id:"msg_1",role:"assistant",status:"completed",content:[
                    {type:"output_text",text:received ? "count received" : "withheld"}]}
                : {type:"function_call",id:"fc_project",name,namespace,call_id:"call_project",arguments:"{}"};
            response.writeHead(200, {"Content-Type":"text/event-stream"});
            function send(type, data) {
                response.write("event: " + type + "\ndata: " + JSON.stringify({type,...data}) + "\n\n");
            }
            send("response.created",{response:{id:"resp_1"}});
            send("response.output_item.added",{item});
            send("response.output_item.done",{item});
            send("response.completed",{response:{id:"resp_1",usage:{input_tokens:4,output_tokens:1,total_tokens:5}}});
            response.end();
        });
        server.listen(0,"127.0.0.1", () => console.log(server.address().port));
    "#;

    #[cfg(all(feature = "e2e", target_os = "macos"))]
    fn exercise_paired_cli(provider: NativeProvider) -> Result<()> {
        use std::process::Stdio;
        let open_code = provider == NativeProvider::OpenCode;
        let codex = provider == NativeProvider::Codex;
        smol::block_on(smol::future::or(
            async {
                let directory = tempfile::tempdir()?;
                let root = directory.path().canonicalize()?;
                let project = root.join("orders 工作树");
                std::fs::create_dir(&project)?;
                let binary = if open_code {
                    PathBuf::from(
                        std::env::var_os("LUMA_TEST_OPENCODE_EXECUTABLE").context("Missing CLI")?,
                    )
                } else if codex {
                    which::which("codex")?
                } else {
                    which::which("claude")?
                }
                .canonicalize()?;
                let node = which::which("node")?.canonicalize()?;
                let mut cli = Command::new(&binary);
                cli.current_dir(&project);
                let pairing = TerminalPairing::for_provider(provider, &mut cli)?;
                let scope = pairing.scope.clone();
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
                let source = if codex {
                    CODEX_MODEL
                } else if open_code {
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
                let process = if codex {
                    let home = root.join("codex");
                    std::fs::create_dir(&home)?;
                    std::fs::write(
                        home.join("config.toml"),
                        format!(
                            r#"
                        model_provider = "fixture"
                        model = "gpt-5.4"
                        check_for_update_on_startup = false
                        cli_auth_credentials_store = "file"
                        chatgpt_base_url = "http://127.0.0.1:{port}/backend-api"
                        openai_base_url = "http://127.0.0.1:{port}/v1"
                        [analytics]
                        enabled = false
                        [features]
                        enable_request_compression = false
                        [model_providers.fixture]
                        name = "fixture"
                        base_url = "http://127.0.0.1:{port}/v1"
                        wire_api = "responses"
                        requires_openai_auth = false
                        request_max_retries = 0
                        stream_max_retries = 0
                        [projects.{}]
                        trust_level = "trusted"
                    "#,
                            json!(project)
                        ),
                    )?;
                    local()
                        .arg(&binary)
                        .args(cli.get_args())
                        .args([
                            "exec",
                            "--ephemeral",
                            "--skip-git-repo-check",
                            "--json",
                            "use the fixture tool",
                        ])
                        .env("CODEX_HOME", home)
                        .env("SHELL", "/bin/sh")
                        .env("NO_PROXY", "127.0.0.1,localhost")
                        .spawn()?
                } else if open_code {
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
                    let executor = crate::native::tests::executor();
                    let stream = pairing.connect(id, &executor).await?;
                    ensure!(!socket.exists(), "Pairing listener was not retired");
                    let peer = peer_pid(&stream)?;
                    ensure!(
                        verify_peer(peer, id, &binary, &root, open_code).is_err(),
                        "Wrong worktree was accepted"
                    );
                    ensure!(
                        verify_peer(
                            peer,
                            Pid::from_u32(std::process::id()),
                            &binary,
                            &project,
                            open_code
                        )
                        .is_err(),
                        "Wrong parent was accepted"
                    );
                    serve_scoped(stream, scope, &executor, async || {
                        verify_peer(peer, id, &binary, &project, open_code)?;
                        reads.set(reads.get() + 1);
                        Ok(3)
                    })
                    .await
                };
                let (_, output) =
                    futures::try_join!(drive, async { anyhow::Ok(process.output().await?) })?;
                ensure!(output.status.success(), "Native CLI failed");
                if open_code || codex {
                    let mut confirmed = false;
                    for line in std::str::from_utf8(&output.stdout)?.lines() {
                        let frame: Value = serde_json::from_str(line)?;
                        if frame.to_string().contains("count received") {
                            confirmed = true;
                        }
                    }
                    ensure!(
                        confirmed && reads.get() == 1,
                        "CLI did not confirm MCP read"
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
