use anyhow::{Context as _, Result, ensure};
#[cfg(target_os = "macos")]
use futures::AsyncReadExt as _;
#[cfg(any(target_os = "linux", all(test, unix)))]
use std::{collections::BTreeSet, path::Path};
#[cfg(target_os = "macos")]
use zeroize::Zeroizing;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct Process {
    pub(crate) pid: u32,
    pub(crate) group: u32,
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub(crate) async fn child_groups(_: u32) -> Result<Vec<u32>> {
    Ok(Vec::new())
}

#[cfg(target_os = "macos")]
pub(crate) async fn query(tool: &str, args: &[&str]) -> Result<Zeroizing<Vec<u8>>> {
    use std::process::Stdio;
    const LIMIT: u64 = 1024 * 1024;
    let mut process = smol::process::Command::new(tool)
        .env_clear()
        .env("LC_ALL", "en_US.UTF-8")
        .args(args)
        .kill_on_drop(true)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let mut bytes = Zeroizing::new(Vec::new());
    process
        .stdout
        .take()
        .context("Missing process information")?
        .take(LIMIT + 1)
        .read_to_end(&mut bytes)
        .await?;
    ensure!(
        bytes.len() <= LIMIT as usize,
        "Too much build process information"
    );
    let status = process.status().await?;
    ensure!(
        status.success() || (status.code() == Some(1) && bytes.is_empty()),
        "Cannot inspect build processes"
    );
    Ok(bytes)
}

#[cfg(target_os = "macos")]
pub(crate) fn in_session(pid: u32, group: u32) -> bool {
    use rustix::process::{Pid, getpgid, getsid};
    let Some(pid) = i32::try_from(pid).ok().and_then(Pid::from_raw) else {
        return false;
    };
    group > 1
        && getpgid(Some(pid)).is_ok_and(|id| id.as_raw_pid() as u32 == group)
        && getsid(Some(pid)).is_ok_and(|id| id.as_raw_pid() as u32 == group)
}

#[cfg(target_os = "macos")]
pub(crate) async fn child_groups(group: u32) -> Result<Vec<u32>> {
    if !in_session(group, group) {
        return Ok(Vec::new());
    }
    // A single-use Gradle daemon starts a session of its own. pgrep -P
    // restricts candidates to direct children without printing arguments.
    let children = query("/usr/bin/pgrep", &["-P", &group.to_string()]).await?;
    let groups: Vec<_> = std::str::from_utf8(&children)?
        .lines()
        .filter_map(|pid| pid.parse::<u32>().ok())
        .filter(|pid| in_session(*pid, *pid))
        .collect();
    ensure!(groups.len() <= 32, "Too many build child groups");
    Ok(groups)
}

#[cfg(target_os = "linux")]
pub(crate) async fn child_groups(group: u32) -> Result<Vec<u32>> {
    smol::unblock(move || {
        Ok(proc_tree(Path::new("/proc"), group)?
            .into_iter()
            .filter(|process| process.pid == process.group && process.group != group)
            .map(|process| process.group)
            .collect())
    })
    .await
}

#[cfg(any(target_os = "linux", all(test, unix)))]
pub(crate) fn proc_tree(root: &Path, group: u32) -> Result<Vec<Process>> {
    use std::fs;
    let mut found = Vec::new();
    let mut pending = vec![(group, None)];
    let mut visited = BTreeSet::new();
    let mut threads = 4096usize;
    while let Some((pid, parent)) = pending.pop() {
        if pid <= 1 || !visited.insert(pid) {
            continue;
        }
        ensure!(visited.len() <= 256, "Too many build processes");
        let directory = root.join(pid.to_string());
        let Ok(stat) = fs::read_to_string(directory.join("stat")) else {
            continue;
        };
        let Some((_, fields)) = stat.rsplit_once(") ") else {
            continue;
        };
        let mut ids = fields
            .split_ascii_whitespace()
            .skip(1)
            .map(str::parse::<u32>);
        let (Some(Ok(ppid)), Some(Ok(pgid)), Some(Ok(session))) =
            (ids.next(), ids.next(), ids.next())
        else {
            continue;
        };
        if pgid != session
            || !match parent {
                None => pgid == group,
                Some(Process {
                    pid: owner,
                    group: expected,
                }) => ppid == owner && (pgid == expected || (owner == group && pgid == pid)),
            }
        {
            continue;
        }
        let process = Process { pid, group: pgid };
        found.push(process);
        // Linux records a fork on its initiating thread. In a build JVM
        // that thread is often a worker rather than the main thread.
        if let Ok(tasks) = fs::read_dir(directory.join("task")) {
            for task in tasks {
                threads = threads.checked_sub(1).context("Too many build threads")?;
                if let Ok(children) = fs::read_to_string(task?.path().join("children")) {
                    for child in children.split_ascii_whitespace() {
                        ensure!(pending.len() < 256, "Too many build children");
                        pending.push((child.parse()?, Some(process)));
                    }
                }
            }
        }
    }
    Ok(found)
}
