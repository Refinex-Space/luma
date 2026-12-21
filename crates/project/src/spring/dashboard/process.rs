use super::{Health, Launch, build::BuildCommand, monitor};
use anyhow::{Context as _, Result, ensure};
use futures::{AsyncReadExt as _, FutureExt as _, channel::oneshot};
use gpui::BackgroundExecutor;
use std::{
    path::PathBuf,
    process::Stdio,
    sync::Arc,
    time::{Duration, Instant},
};
use util::{ResultExt as _, process::Child};

#[derive(Clone)]
pub(super) struct Identity {
    observed: (u32, u32),
    group: u32,
    java: PathBuf,
    cwd: PathBuf,
    main: String,
    marker: String,
}

impl Identity {
    #[cfg(all(test, target_os = "macos"))]
    pub(super) fn separate_group(&self) -> bool {
        self.group != self.observed.1
    }

    pub(super) async fn health(
        &self,
        port: u16,
        path: &str,
        executor: &BackgroundExecutor,
    ) -> Result<Health> {
        monitor::health(
            self.group,
            self.observed,
            &self.java,
            &self.cwd,
            &self.main,
            &self.marker,
            port,
            path,
            executor,
        )
        .await
    }
}

pub(super) enum Update {
    Line(String),
    Observed(Identity, u32, Vec<u16>),
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    Launcher(u32),
    Unknown,
}

struct Owned(Child);

impl Drop for Owned {
    fn drop(&mut self) {
        if self.0.try_status().is_ok_and(|status| status.is_none()) {
            self.0.kill().log_err();
        }
    }
}

#[cfg(unix)]
fn group(id: u32) -> Result<rustix::process::Pid> {
    let pid =
        rustix::process::Pid::from_raw(id.try_into()?).context("Invalid application process")?;
    ensure!(
        rustix::process::getpgid(Some(pid))? == pid,
        "Application process group changed"
    );
    Ok(pid)
}

#[cfg(unix)]
fn signal(id: u32, signal: rustix::process::Signal) -> Result<()> {
    if let Err(error) = rustix::process::kill_process_group(group(id)?, signal)
        && error != rustix::io::Errno::SRCH
    {
        return Err(error.into());
    }
    Ok(())
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
async fn wait_for_exit(
    child: &mut Child,
    executor: &BackgroundExecutor,
) -> Result<std::process::ExitStatus> {
    use rustix::process::{Pid, Signal, WaitId, WaitIdOptions, kill_process_group, waitid};
    let pid = Pid::from_raw(child.id().try_into()?).context("Invalid application PID")?;
    // Leave the session leader waitable until its group has been cleaned up.
    // While we own the unreaped child the kernel cannot reuse its PID.
    loop {
        match waitid(
            WaitId::Pid(pid),
            WaitIdOptions::NOHANG | WaitIdOptions::EXITED | WaitIdOptions::NOWAIT,
        ) {
            Ok(Some(_)) => break,
            Ok(None) => executor.timer(Duration::from_millis(150)).await,
            Err(rustix::io::Errno::INTR) => continue,
            Err(error) => return Err(error.into()),
        }
    }
    let cleanup = kill_process_group(pid, Signal::KILL);
    let status = child.status().await?;
    // On Darwin an unreaped leader with no live group members yields EPERM.
    // Accept that result only if the group vanished when the leader was reaped.
    if let Err(error) = cleanup
        && error != rustix::io::Errno::SRCH
        && !(cfg!(target_os = "macos")
            && error == rustix::io::Errno::PERM
            && rustix::process::test_kill_process_group(pid) == Err(rustix::io::Errno::SRCH))
    {
        return Err(error.into());
    }
    Ok(status)
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
async fn wait_for_exit(
    child: &mut Child,
    _executor: &BackgroundExecutor,
) -> Result<std::process::ExitStatus> {
    Ok(child.status().await?)
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
async fn confirm_exit(
    group: u32,
    worker: Option<u32>,
    executor: &BackgroundExecutor,
) -> Result<()> {
    use rustix::process::{Pid, test_kill_process_group};
    for id in std::iter::once(group).chain(worker.filter(|id| *id != group)) {
        let pid = Pid::from_raw(id.try_into()?).context("Invalid Spring Boot group")?;
        for attempt in 0..=20 {
            if test_kill_process_group(pid) == Err(rustix::io::Errno::SRCH) {
                break;
            }
            ensure!(
                attempt < 20,
                "Spring Boot process group cleanup could not be confirmed"
            );
            executor.timer(Duration::from_millis(80)).await;
        }
    }
    Ok(())
}

async fn terminate(
    child: &mut Child,
    worker: Option<u32>,
    executor: &BackgroundExecutor,
) -> Result<()> {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        use rustix::process::Signal;
        let id = child.id();
        // Gradle can start a single-use daemon with its own session. Signal it
        // only while we can still verify both ends of that relationship.
        if let Some(worker) = worker.filter(|worker| *worker != id)
            && monitor::child_groups(id).await?.contains(&worker)
        {
            signal(worker, Signal::TERM).log_err();
        }
        signal(id, Signal::TERM).log_err();
        futures::select_biased! {
            status=wait_for_exit(child,executor).fuse()=>{status?;return Ok(());},
            _=executor.timer(Duration::from_secs(3)).fuse()=>{}
        }
        if let Some(worker) = worker.filter(|worker| *worker != id)
            && monitor::child_groups(id).await?.contains(&worker)
        {
            signal(worker, Signal::KILL).log_err();
        }
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    if child.try_status()?.is_some() {
        return Ok(());
    }
    child.kill()?;
    futures::select_biased! {
        status=wait_for_exit(child,executor).fuse()=>{status?;},
        _=executor.timer(Duration::from_secs(2)).fuse()=>anyhow::bail!("Spring Boot process did not stop"),
    }
    Ok(())
}

fn collect_sensitive<'a>(args: impl Iterator<Item = &'a str>, sensitive: &mut Vec<String>) {
    let mut next = false;
    for arg in args {
        let lower = arg.to_ascii_lowercase();
        if next {
            sensitive.push(arg.to_string());
            next = false;
        }
        if [
            "password",
            "passwd",
            "secret",
            "token",
            "cookie",
            "authorization",
            "credential",
            "key",
            "jdbc:",
            "connectionstring",
        ]
        .iter()
        .any(|name| lower.contains(name))
        {
            if let Some((_, value)) = arg.split_once('=') {
                sensitive.push(value.to_owned());
            } else {
                next = true;
            }
        }
    }
}

fn redact(line: &[u8], sensitive: &[String]) -> String {
    let text = String::from_utf8_lossy(line);
    let lower = text.to_ascii_lowercase();
    if [
        "password",
        "passwd",
        "credential",
        "authorization",
        "cookie",
        "secret",
        "token",
        "api_key",
        "api-key",
        "apikey",
        "private key",
        "jdbc:",
        "bearer ",
        "-dluma.boot.run=",
        "connectionstring",
        "access_key",
        "spring.datasource",
    ]
    .iter()
    .any(|name| lower.contains(name))
        || (lower.contains("://") && lower.contains('@'))
    {
        return "[redacted]".into();
    }
    let text = text
        .chars()
        .filter(|ch| *ch == '\t' || !ch.is_control())
        .collect::<String>();
    if sensitive
        .iter()
        .any(|value| !value.is_empty() && text.contains(value))
    {
        return "[redacted]".into();
    }
    text
}

async fn pipe(
    mut input: impl futures::AsyncRead + Unpin,
    output: async_channel::Sender<Update>,
    sensitive: Arc<Vec<String>>,
) -> Result<()> {
    let mut chunk = [0u8; 4096];
    let mut line = Vec::new();
    let mut oversized = false;
    loop {
        let count = input.read(&mut chunk).await?;
        for &byte in chunk
            .iter()
            .take(count)
            .chain((count == 0).then_some(&b'\n'))
        {
            match byte {
                b'\n' | b'\r' => {
                    if !line.is_empty() || oversized {
                        let message = if oversized {
                            "[long log line omitted]".to_owned()
                        } else {
                            redact(&line, &sensitive)
                        };
                        if output.send(Update::Line(message)).await.is_err() {
                            return Ok(());
                        }
                        line.clear();
                        oversized = false;
                    }
                }
                _ if line.len() < 4096 => line.push(byte),
                _ => oversized = true,
            }
        }
        if count == 0 {
            return Ok(());
        }
    }
}

pub(super) async fn run(
    prepared: BuildCommand,
    launch: Launch,
    marker: String,
    reply: Option<oneshot::Sender<Result<u32>>>,
    stop: async_channel::Receiver<()>,
    output: async_channel::Sender<Update>,
    executor: BackgroundExecutor,
) -> Result<Option<i32>> {
    let BuildCommand {
        command,
        guard: _guard,
    } = prepared;
    ensure!(!stop.is_closed(), "Spring Boot launch cancelled");
    let mut owned = Owned(
        Child::spawn(command, Stdio::null(), Stdio::piped(), Stdio::piped())
            .map_err(|_| anyhow::anyhow!("Cannot start Spring Boot with the selected launcher"))?,
    );
    let child = &mut owned.0;
    let id = child.id();
    #[cfg(unix)]
    if group(id).is_err() && child.try_status()?.is_none() {
        // Never signal a group if the child failed to establish its own session.
        std::ops::DerefMut::deref_mut(child).kill()?;
        child.status().await?;
        anyhow::bail!("Could not isolate the Spring Boot process group");
    }
    if let Some(reply) = reply
        && reply.send(Ok(id)).is_err()
    {
        terminate(child, None, &executor).await?;
        anyhow::bail!("Java debug adapter closed during launch");
    }
    let mut sensitive = launch
        .env
        .values()
        .filter(|value| !value.is_empty())
        .cloned()
        .collect::<Vec<_>>();
    collect_sensitive(
        launch
            .vm_args
            .iter()
            .chain(&launch.args)
            .map(String::as_str),
        &mut sensitive,
    );
    let sensitive = Arc::new(sensitive);
    let stdout = child.stdout.take().context("Missing application output")?;
    let stderr = child
        .stderr
        .take()
        .context("Missing application error stream")?;
    let readers = executor.spawn({
        let output = output.clone();
        async move {
            futures::try_join!(
                pipe(stdout, output.clone(), sensitive.clone()),
                pipe(stderr, output, sensitive)
            )?;
            anyhow::Ok(())
        }
    });
    let identity = Identity {
        observed: (id, id),
        group: id,
        java: launch.java,
        cwd: launch.cwd,
        main: launch.main,
        marker,
    };
    let mut worker = None;
    let started = Instant::now();
    let mut last_confirmed = started;
    let mut expired = false;
    let outcome = loop {
        let observation = async {
            #[cfg(any(target_os = "macos", target_os = "linux"))]
            {
                executor
                    .timer(Duration::from_millis(if worker.is_some() {
                        1500
                    } else {
                        350
                    }))
                    .await;
                monitor::observe(
                    id,
                    &identity.java,
                    &identity.cwd,
                    &identity.main,
                    &identity.marker,
                    &executor,
                )
                .await
            }
            #[cfg(not(any(target_os = "macos", target_os = "linux")))]
            {
                executor.timer(Duration::from_secs(1)).await;
                Ok::<_, anyhow::Error>(None::<monitor::Observed>)
            }
        };
        let observed = futures::select_biased! {
            _ = stop.recv().fuse() => break None,
            status = wait_for_exit(child,&executor).fuse() => break Some(status?),
            observation = observation.fuse() => observation,
        };
        let update = match observed {
            Ok(Some(observed)) => {
                worker = Some(observed.group);
                last_confirmed = Instant::now();
                Update::Observed(
                    Identity {
                        observed: (observed.pid, observed.group),
                        ..identity.clone()
                    },
                    observed.pid,
                    observed.ports,
                )
            }
            _ => {
                #[cfg(any(target_os = "macos", target_os = "linux"))]
                {
                    if last_confirmed.elapsed()
                        > Duration::from_secs(if worker.is_some() { 12 } else { 120 })
                    {
                        expired = true;
                        break None;
                    }
                    Update::Unknown
                }
                #[cfg(not(any(target_os = "macos", target_os = "linux")))]
                {
                    Update::Launcher(id)
                }
            }
        };
        if output.send(update).await.is_err() {
            break None;
        }
    };
    if outcome.is_none() {
        terminate(child, worker, &executor).await?;
    }
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    confirm_exit(id, worker, &executor).await?;
    futures::select_biased! {
        result=readers.fuse()=>result?,
        _=executor.timer(Duration::from_secs(1)).fuse()=>anyhow::bail!("Application output still held by a child process"),
    }
    ensure!(
        !expired,
        "Cannot verify the application JVM. Check the JDK, working directory and build configuration"
    );
    Ok(outcome.map(|status| status.code().unwrap_or(-1)))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn logs_redact_split_arguments_and_overlapping_values() {
        let mut sensitive = vec!["prefix".to_owned(), "prefix-sentinel".to_owned()];
        collect_sensitive(
            ["--password", "synthetic-sentinel", "--api-key=local-marker"].into_iter(),
            &mut sensitive,
        );
        for line in [
            "prefix-sentinel",
            "synthetic-sentinel",
            "local-marker",
            "jdbc:opaque",
        ] {
            assert_eq!(redact(line.as_bytes(), &sensitive), "[redacted]");
        }
        assert_eq!(
            redact(b"Application started", &sensitive),
            "Application started"
        );
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[gpui::test]
    async fn sole_exited_leader_keeps_its_nonzero_exit_code(cx: &mut gpui::TestAppContext) {
        cx.executor().allow_parking();
        let mut child = Child::spawn(
            std::process::Command::new("/usr/bin/false"),
            Stdio::null(),
            Stdio::null(),
            Stdio::null(),
        )
        .expect("child");
        let executor = cx.executor();
        let status = wait_for_exit(&mut child, &executor).fuse();
        futures::pin_mut!(status);
        loop {
            let delay = Duration::from_millis(30);
            futures::select_biased! {
                outcome=status=>{assert_eq!(outcome.expect("sole leader reaped").code(),Some(1));break;},
                _=smol::unblock(move||std::thread::sleep(delay)).fuse()=>executor.advance_clock(delay),
            }
        }
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[gpui::test]
    async fn parent_exit_does_not_leave_a_group_member_behind(cx: &mut gpui::TestAppContext) {
        use rustix::process::{Pid, test_kill_process_group};
        cx.executor().allow_parking();
        let mut command = std::process::Command::new("/bin/sh");
        command.args([
            "-c",
            "(trap '' TERM; exec /bin/sleep 5) </dev/null >/dev/null 2>&1 & exit 19",
        ]);
        let mut child =
            Child::spawn(command, Stdio::null(), Stdio::null(), Stdio::null()).expect("group");
        let group = Pid::from_raw(child.id() as i32).expect("pid");
        let executor = cx.executor();
        let result = async {
            wait_for_exit(&mut child, &executor).await?;
            confirm_exit(group.as_raw_pid() as u32, None, &executor).await
        };
        let mut result = Box::pin(result.fuse());
        loop {
            let delay = Duration::from_millis(30);
            futures::select_biased! {
                outcome=result=>{outcome.expect("owned group cleanup");break;},
                _=smol::unblock(move||std::thread::sleep(delay)).fuse()=>executor.advance_clock(delay),
            }
        }
        assert_eq!(test_kill_process_group(group), Err(rustix::io::Errno::SRCH));
    }
}
