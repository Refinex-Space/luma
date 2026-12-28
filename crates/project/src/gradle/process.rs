use anyhow::{Context as _, Result, ensure};
use async_channel::{Receiver, TryRecvError};
use futures::FutureExt as _;
use gpui::BackgroundExecutor;
use std::{
    process::{Command, Stdio},
    time::Duration,
};
use util::{ResultExt as _, process::Child};

struct Launcher(Child);

impl Drop for Launcher {
    fn drop(&mut self) {
        // A successful wait released the PID. Never send another signal to it.
        if self.0.try_status().is_ok_and(|status| status.is_none()) {
            self.0.kill().log_err();
        }
    }
}

pub(super) async fn execute(
    command: Command,
    importing: bool,
    cancelled: Receiver<()>,
    executor: BackgroundExecutor,
) -> Result<()> {
    let status = execute_status(command, importing, cancelled, executor)
        .await?
        .context(i18n::t("Gradle operation cancelled."))?;
    if !status.success() {
        let failure = if importing {
            i18n::t(
                "Gradle import failed. Check the Wrapper, build scripts, offline cache and Gradle JVM.",
            )
        } else {
            i18n::t(
                "Gradle task failed. Check the build reports, toolchains and offline dependencies.",
            )
        };
        anyhow::bail!("{failure} ({status})");
    }
    Ok(())
}

// A non-zero exit may still have a complete set of failed test events.
pub(super) async fn execute_status(
    command: Command,
    importing: bool,
    cancelled: Receiver<()>,
    executor: BackgroundExecutor,
) -> Result<Option<std::process::ExitStatus>> {
    let start =
        i18n::t("Could not start Gradle. Check the installation and executable permissions.");
    let timeout =
        i18n::t("Gradle timed out. Check the Wrapper, available JVMs and offline dependencies.");
    if !matches!(cancelled.try_recv(), Err(TryRecvError::Empty)) {
        return Ok(None);
    }
    // Build scripts can print credentials and arbitrary application data.
    let child = Child::spawn(command, Stdio::null(), Stdio::null(), Stdio::null())
        .ok()
        .context(start)?;
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    let child = sessions::isolate(child).await.ok().context(start)?;
    let mut launcher = Launcher(child);
    let child = &mut launcher.0;

    let limit = Duration::from_secs(if importing { 180 } else { 1800 });
    let result = futures::select_biased! {
        _ = cancelled.recv().fuse() => Err(None),
        _ = executor.timer(limit).fuse() => Err(Some(timeout)),
        status = child.status().fuse() => status.map_err(|_| Some(start)),
    };
    match result {
        Ok(status) => Ok(Some(status)),
        Err(message) => {
            let unconfirmed = i18n::t("Could not confirm cancellation");
            futures::select_biased! {
                stopped = terminate(child, &executor).fuse() => stopped.ok().context(unconfirmed)?,
                _ = executor.timer(Duration::from_secs(5)).fuse() => anyhow::bail!("{unconfirmed}"),
            }
            if let Some(message) = message {
                anyhow::bail!("{message}");
            }
            Ok(None)
        }
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
use sessions::terminate;

#[cfg(any(target_os = "macos", target_os = "linux"))]
mod sessions {
    use super::*;
    use crate::build_process::child_groups;
    use rustix::{
        io::Errno,
        process::{
            Pid, Signal, WaitId, WaitIdOptions, getpgid, getsid, kill_process_group,
            test_kill_process_group, waitid,
        },
    };

    pub(super) fn leader(id: u32) -> Result<Pid> {
        ensure!(id > 1, "Invalid Gradle session");
        let pid = Pid::from_raw(id.try_into()?).context("Invalid Gradle PID")?;
        ensure!(
            getpgid(Some(pid))? == pid && getsid(Some(pid))? == pid,
            "Gradle session changed"
        );
        Ok(pid)
    }

    pub(super) async fn isolate(mut child: Child) -> Result<Child> {
        if leader(child.id()).is_err() && child.try_status()?.is_none() {
            // setsid failed. Only the direct child can be addressed safely.
            std::ops::DerefMut::deref_mut(&mut child).kill()?;
            child.status().await?;
            anyhow::bail!("Gradle launcher has no private session");
        }
        Ok(child)
    }

    async fn children(launcher: Pid, executor: &BackgroundExecutor) -> Result<Vec<u32>> {
        // --no-daemon still permits a single-use JVM in a separate session. Pause
        // the launcher before discovery so it cannot fork again or reap a child's
        // PID between verifying the parent relationship and signalling the group.
        kill_process_group(launcher, Signal::STOP)?;
        let options = WaitIdOptions::STOPPED
            | WaitIdOptions::EXITED
            | WaitIdOptions::NOHANG
            | WaitIdOptions::NOWAIT;
        loop {
            match waitid(WaitId::Pid(launcher), options) {
                Ok(Some(status)) => {
                    ensure!(status.stopped(), "Gradle launcher already exited");
                    break;
                }
                Ok(None) => executor.timer(Duration::from_millis(10)).await,
                Err(Errno::INTR) => continue,
                Err(error) => return Err(error.into()),
            }
        }
        child_groups(launcher.as_raw_pid() as u32).await
    }

    pub(super) async fn terminate(child: &mut Child, executor: &BackgroundExecutor) -> Result<()> {
        let launcher = leader(child.id())?;
        let workers = futures::select_biased! {
            result = children(launcher, executor).fuse() => result,
            _ = executor.timer(Duration::from_secs(2)).fuse() => Err(anyhow::anyhow!("Gradle child lookup timed out")),
        };
        let mut verified = workers.is_ok();
        let mut groups = Vec::new();
        if let Ok(workers) = workers {
            for id in workers {
                if let Ok(worker) = leader(id) {
                    groups.push(worker);
                } else {
                    verified = false;
                }
            }
        }
        // Always release the stopped launcher, including when discovery failed.
        groups.push(launcher);
        for group in &groups {
            if let Err(error) = kill_process_group(*group, Signal::KILL)
                && error != Errno::SRCH
            {
                verified = false;
            }
        }
        child.status().await?;
        loop {
            groups.retain(|group| test_kill_process_group(*group) != Err(Errno::SRCH));
            if groups.is_empty() {
                ensure!(verified, "Gradle worker cleanup could not be confirmed");
                return Ok(());
            }
            executor.timer(Duration::from_millis(40)).await;
        }
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
async fn terminate(child: &mut Child, _executor: &BackgroundExecutor) -> Result<()> {
    child.kill()?;
    child.status().await?;
    #[cfg(windows)]
    loop {
        match child.has_running_processes()? {
            Some(false) => break,
            Some(true) => _executor.timer(Duration::from_millis(40)).await,
            None => anyhow::bail!("Gradle job tracking unavailable"),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[gpui::test]
    async fn pending_or_closed_cancellation_prevents_spawn(cx: &mut gpui::TestAppContext) {
        for closed in [false, true] {
            let (sender, cancelled) = async_channel::bounded(1);
            if closed {
                assert!(sender.close());
            } else {
                sender.try_send(()).expect("cancel");
            }
            let error = execute(Command::new(""), false, cancelled, cx.executor())
                .await
                .expect_err("cancel before attempting to launch");
            assert_eq!(error.to_string(), i18n::t("Gradle operation cancelled."));
        }
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[gpui::test]
    async fn cancellation_reaps_the_launcher_and_its_independent_session(
        cx: &mut gpui::TestAppContext,
    ) {
        use rustix::{io::Errno, process::test_kill_process_group};
        use std::{fs, time::Instant};

        #[cfg(target_os = "macos")]
        let worker = r#"/usr/bin/perl -MPOSIX -e 'POSIX::setsid() > 1 or die; exec "/bin/sh", "-c", q{echo "$$" > worker; exec /bin/sleep 10}' &"#;
        #[cfg(target_os = "linux")]
        let worker = r#"/usr/bin/setsid /bin/sh -c 'echo "$$" > worker; exec /bin/sleep 10' &"#;
        let executor = cx.executor();
        executor.allow_parking();
        for trigger in ["message", "closed", "timeout"] {
            let temp = tempfile::tempdir().expect("private launcher directory");
            let mut command = Command::new("/bin/sh");
            command
                .current_dir(temp.path())
                .env_clear()
                .arg("-c")
                .arg(format!("echo $$ > launcher\n{worker}\nwait"));
            let (sender, cancelled) = async_channel::bounded(1);
            let running = execute(command, true, cancelled, executor.clone()).fuse();
            futures::pin_mut!(running);
            let start = Instant::now();
            let mut groups = None;
            let result = loop {
                // The real shell needs CPU time before we advance GPUI's virtual clock.
                let tick = Duration::from_millis(10);
                futures::select_biased! {
                    result = running => break result,
                    _ = smol::unblock(move || std::thread::sleep(tick)).fuse() => executor.advance_clock(tick),
                }
                assert!(
                    start.elapsed() < Duration::from_secs(8),
                    "launcher did not stop"
                );
                if groups.is_some() {
                    continue;
                }
                let pid = |name: &str| {
                    fs::read_to_string(temp.path().join(name))
                        .ok()?
                        .trim()
                        .parse::<u32>()
                        .ok()
                };
                if let (Some(launcher), Some(worker)) = (pid("launcher"), pid("worker")) {
                    assert_ne!(launcher, worker);
                    groups = Some([
                        sessions::leader(launcher).expect("launcher session"),
                        sessions::leader(worker).expect("worker session"),
                    ]);
                    match trigger {
                        "message" => sender.try_send(()).expect("cancel"),
                        "closed" => assert!(sender.close()),
                        _ => executor.advance_clock(Duration::from_secs(181)),
                    }
                }
            };
            let expected = if trigger == "timeout" {
                i18n::t(
                    "Gradle timed out. Check the Wrapper, available JVMs and offline dependencies.",
                )
            } else {
                i18n::t("Gradle operation cancelled.")
            };
            assert_eq!(result.expect_err("interrupted").to_string(), expected);
            for group in groups.expect("fixture started") {
                assert_eq!(test_kill_process_group(group), Err(Errno::SRCH));
            }
        }
    }
}
