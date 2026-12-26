use super::launch::Launch;
use anyhow::{Context as _, Result, anyhow, bail, ensure};
use futures::{
    AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, StreamExt as _, io::BufReader,
    stream::BoxStream,
};
use serde_json::{Value, json};
use std::{collections::VecDeque, process::Stdio, time::Duration};
use util::{ResultExt as _, process::Child};

#[derive(Debug, thiserror::Error)]
#[error("Native request {method} failed ({code})")]
pub(super) struct Rejection {
    pub method: &'static str,
    pub code: i64,
}

const FRAME_LIMIT: usize = 32 * 1024 * 1024;

struct Owner(Child);

impl Drop for Owner {
    fn drop(&mut self) {
        self.0.kill().log_err();
    }
}

pub(super) struct Wire {
    owner: Owner,
    instance: uuid::Uuid,
    pub(super) experimental: bool,
    pub executor: gpui::BackgroundExecutor,
    input: smol::process::ChildStdin,
    frames: BoxStream<'static, Result<(Value, usize)>>,
    queued: VecDeque<Value>,
    sequence: u64,
    controls: collections::HashSet<u64>,
    _module: Option<tempfile::NamedTempFile>,
}

impl Wire {
    pub(super) fn instance_id(&self) -> uuid::Uuid {
        self.instance
    }

    pub fn spawn(launch: Launch) -> Result<Self> {
        #[cfg(unix)]
        let launch = {
            use std::os::unix::process::CommandExt as _;
            let mut launch = launch;
            // macOS dispatch workers block SIGCHLD. A runtime inheriting that
            // mask can wait until the hook timeout even after its child exits.
            // SAFETY: Only async-signal-safe functions run between fork and exec.
            unsafe {
                launch.command.pre_exec(|| {
                    let mut mask = std::mem::MaybeUninit::<libc::sigset_t>::uninit();
                    if libc::sigemptyset(mask.as_mut_ptr()) != 0
                        || libc::sigaddset(mask.as_mut_ptr(), libc::SIGCHLD) != 0
                        || libc::sigprocmask(libc::SIG_UNBLOCK, mask.as_ptr(), std::ptr::null_mut())
                            != 0
                    {
                        return Err(std::io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
            launch
        };
        // Child::spawn includes a debug rendering of the command on failure. Do not propagate it.
        let mut owner = Owner(
            Child::spawn(
                launch.command,
                Stdio::piped(),
                Stdio::piped(),
                Stdio::null(),
            )
            .map_err(|_| anyhow!("Could not launch native runtime"))?,
        );
        let input = owner.0.stdin.take().context("Missing runtime input")?;
        let output = owner.0.stdout.take().context("Missing runtime output")?;
        // Keep the partial frame inside the stream across select! cancellation.
        let frames = futures::stream::try_unfold(BufReader::new(output), |mut output| async move {
            let mut line = Vec::new();
            let count = (&mut output)
                .take((FRAME_LIMIT + 1) as u64)
                .read_until(b'\n', &mut line)
                .await?;
            if count == 0 {
                return Ok(None);
            }
            ensure!(count <= FRAME_LIMIT, "Native event exceeds 32 MiB");
            ensure!(line.last() == Some(&b'\n'), "Incomplete native event");
            let frame: Value =
                serde_json::from_slice(&line).map_err(|_| anyhow!("Invalid native JSON frame"))?;
            ensure!(frame.is_object(), "Expected a native JSON object");
            Ok(Some(((frame, count), output)))
        })
        .boxed();
        Ok(Self {
            owner,
            instance: uuid::Uuid::new_v4(),
            experimental: false,
            executor: launch.executor,
            input,
            frames,
            queued: VecDeque::new(),
            sequence: 0,
            controls: Default::default(),
            _module: launch.module,
        })
    }

    pub async fn write(&mut self, frame: Value) -> Result<()> {
        let mut bytes = serde_json::to_vec(&frame)?;
        bytes.push(b'\n');
        ensure!(bytes.len() <= FRAME_LIMIT, "Native request exceeds 32 MiB");
        let executor = self.executor.clone();
        smol::future::or(
            async {
                self.input.write_all(&bytes).await?;
                self.input.flush().await?;
                Ok(())
            },
            async {
                executor.timer(Duration::from_secs(10)).await;
                Err(anyhow!("Native runtime stopped reading requests"))
            },
        )
        .await
    }

    async fn read(&mut self) -> Result<(Value, usize)> {
        self.frames
            .next()
            .await
            .context("Native runtime exited. Reopen this thread to resume.")?
    }

    async fn next_frame(&mut self) -> Result<Value> {
        match self.queued.pop_front() {
            Some(frame) => Ok(frame),
            None => Ok(self.read().await?.0),
        }
    }

    pub(super) fn restore(&mut self, mut frames: VecDeque<Value>) {
        frames.append(&mut self.queued);
        self.queued = frames;
    }

    pub async fn next(&mut self) -> Result<Value> {
        let frame = self.next_frame().await?;
        if frame.get("method").is_none() {
            ensure!(
                frame["id"]
                    .as_u64()
                    .is_some_and(|id| self.controls.remove(&id)),
                "Unknown or repeated native control reply"
            );
        }
        Ok(frame)
    }

    // An optional read must never occupy the last slots needed for interactive
    // controls. Keep timed-out IDs in the set so late replies are recognized.
    pub fn can_probe(&self) -> bool {
        self.controls.len() < 8
    }

    pub fn queued(&mut self) -> impl Iterator<Item = Value> + '_ {
        self.queued.drain(..)
    }

    /// Control acknowledgements can depend on our replies to server requests.
    /// Read them through next() so the driver can still answer questions and stop.
    pub async fn control(&mut self, method: &'static str, params: Value) -> Result<u64> {
        ensure!(
            self.controls.len() < 16,
            "Too many unresolved runtime requests"
        );
        let id = self.request(method, params).await?;
        self.controls.insert(id);
        Ok(id)
    }

    async fn request(&mut self, method: &'static str, params: Value) -> Result<u64> {
        self.sequence += 1;
        let id = self.sequence;
        self.write(json!({"id":id,"method":method,"params":params}))
            .await?;
        Ok(id)
    }

    pub async fn call(&mut self, method: &'static str, params: Value) -> Result<Value> {
        let id = self.request(method, params).await?;
        let executor = self.executor.clone();
        smol::future::or(
            async {
                let mut bytes = 0;
                loop {
                    let (mut frame, size) = self.read().await?;
                    if frame.get("method").is_some()
                        || frame["id"]
                            .as_u64()
                            .is_some_and(|id| self.controls.contains(&id))
                    {
                        bytes += size;
                        ensure!(
                            bytes <= 64 * 1024 * 1024 && self.queued.len() < 100_000,
                            "Native event backlog exceeded the replay limit"
                        );
                        self.queued.push_back(frame);
                        continue;
                    }
                    ensure!(frame["id"] == id, "Mismatched reply to {method}");
                    if let Some(error) = frame.get("error") {
                        let code = error["code"]
                            .as_i64()
                            .context("Malformed native error reply")?;
                        ensure!(frame.get("result").is_none(), "Ambiguous native reply");
                        bail!(Rejection { method, code });
                    }
                    ensure!(frame.get("result").is_some(), "Missing result for {method}");
                    return Ok(frame["result"].take());
                }
            },
            async {
                executor
                    .timer(Duration::from_secs(if method == "open" { 55 } else { 15 }))
                    .await;
                Err(anyhow!("Native request {method} timed out"))
            },
        )
        .await
    }

    pub async fn wait_for_turn(&mut self, session: &str) -> Result<String> {
        let executor = self.executor.clone();
        smol::future::or(
            async {
                let mut buffered = VecDeque::new();
                loop {
                    let frame = self.next_frame().await?;
                    let params = &frame["params"];
                    let turn = if params["threadId"] != session {
                        None
                    } else if frame["method"] == "turn/started" {
                        params["turn"]["id"].as_str()
                    } else if frame["method"] == "item/started"
                        && params["item"]["type"] == "contextCompaction"
                    {
                        params["turnId"].as_str()
                    } else {
                        None
                    }
                    .map(str::to_owned);
                    ensure!(buffered.len() < 256, "No compaction turn received");
                    buffered.push_back(frame);
                    if let Some(turn) = turn {
                        buffered.append(&mut self.queued);
                        self.queued = buffered;
                        return Ok(turn);
                    }
                }
            },
            async {
                executor.timer(Duration::from_secs(15)).await;
                Err(anyhow!("Codex did not start compaction"))
            },
        )
        .await
    }

    pub async fn shutdown(mut self) {
        drop(self.input);
        let status = self.owner.0.status();
        let executor = self.executor.clone();
        smol::future::or(
            async {
                status.await.log_err();
            },
            async {
                executor.timer(Duration::from_secs(2)).await;
            },
        )
        .await;
    }

    pub async fn reject(&mut self, id: &Value) -> Result<()> {
        self.write(json!({"id":id,"error":{"code":-32601,"message":"Unsupported native request"}}))
            .await
    }
}
