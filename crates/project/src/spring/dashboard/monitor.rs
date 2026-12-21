use super::Health;
use crate::build_process::Process;
pub(super) use crate::build_process::child_groups;
#[cfg(any(target_os = "linux", all(test, unix)))]
use crate::build_process::proc_tree;
#[cfg(target_os = "macos")]
use crate::build_process::{in_session, query};
use anyhow::{Context as _, Result, ensure};
use futures::{AsyncReadExt as _, AsyncWriteExt as _};
use gpui::{BackgroundExecutor, FutureExt as _};
use smol::net::TcpStream;
use std::{
    collections::BTreeSet,
    net::{Ipv4Addr, SocketAddr},
    path::{Path, PathBuf},
    time::Duration,
};
use zeroize::Zeroizing;

pub(super) struct Observed {
    pub pid: u32,
    pub group: u32,
    pub ports: Vec<u16>,
}

#[derive(Clone)]
struct Target {
    group: u32,
    java: PathBuf,
    cwd: PathBuf,
    main: String,
    marker: String,
}

struct Snapshot {
    process: Process,
    listeners: BTreeSet<SocketAddr>,
    accepted: bool,
}

impl Snapshot {
    fn new(process: Process) -> Self {
        Self {
            process,
            listeners: BTreeSet::new(),
            accepted: false,
        }
    }

    fn listen(&mut self, address: SocketAddr) {
        let ip = address.ip().to_canonical();
        if address.port() != 0 && (ip.is_loopback() || ip.is_unspecified()) {
            self.listeners.insert(SocketAddr::new(ip, address.port()));
        }
    }

    fn can_probe(&self, port: u16) -> bool {
        self.listeners.iter().any(|address| {
            address.port() == port
                && (address.ip().is_unspecified() || address.ip() == Ipv4Addr::LOCALHOST)
        })
    }

    fn observed(self) -> Observed {
        let ports: BTreeSet<_> = self.listeners.iter().map(SocketAddr::port).collect();
        Observed {
            pid: self.process.pid,
            group: self.process.group,
            ports: ports.into_iter().collect(),
        }
    }
}

#[derive(Clone, Copy)]
struct Probe {
    server: u16,
    client: u16,
}

impl Probe {
    fn matches(self, local: SocketAddr, peer: SocketAddr) -> bool {
        local.ip().to_canonical() == Ipv4Addr::LOCALHOST
            && peer.ip().to_canonical() == Ipv4Addr::LOCALHOST
            && local.port() == self.server
            && peer.port() == self.client
    }
}

impl Target {
    async fn new(group: u32, java: &Path, cwd: &Path, main: &str, marker: &str) -> Result<Self> {
        ensure!(
            cfg!(any(target_os = "macos", target_os = "linux")),
            "Cannot verify Spring Boot processes on this platform"
        );
        ensure!(
            group > 1
                && !main.is_empty()
                && !main.contains(char::is_whitespace)
                && marker
                    .strip_prefix("-Dluma.boot.run=")
                    .is_some_and(|value| {
                        value.len() == 32 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
                    }),
            "Invalid Spring Boot process identity"
        );
        Ok(Self {
            group,
            java: smol::fs::canonicalize(java).await?,
            cwd: smol::fs::canonicalize(cwd).await?,
            main: main.to_owned(),
            marker: marker.to_owned(),
        })
    }

    // Maven also carries the marker and main class inside plugin properties.
    // Only accept a VM property followed by the application's own class token.
    fn matches_command<'a>(
        &self,
        mut arguments: impl Iterator<Item = &'a str>,
        flattened: bool,
    ) -> bool {
        let mut marked = false;
        while let Some(argument) = arguments.next() {
            match argument {
                "-cp"
                | "-classpath"
                | "--class-path"
                | "-p"
                | "--module-path"
                | "--upgrade-module-path"
                | "--add-modules"
                | "--add-exports"
                | "--add-opens"
                | "--add-reads"
                | "--limit-modules"
                | "--patch-module" => {
                    if arguments.next().is_none() {
                        return false;
                    }
                }
                "-jar" | "-m" | "--module" => return false,
                _ if argument.starts_with("-Dluma.boot.run=") => {
                    if marked || argument != self.marker {
                        return false;
                    }
                    marked = true;
                }
                _ if argument.starts_with('-') => {}
                _ if argument == self.main => return marked,
                // macOS ps joins argv with spaces. Allow fragments of JDK
                // paths, classpaths and property values, but never skip a
                // different qualified main class to match an application arg.
                _ if flattened && (!argument.contains('.') || argument.contains(['/', ':'])) => {}
                _ => return false,
            }
        }
        false
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    async fn snapshot(&self, _: Option<Probe>) -> Result<Option<Snapshot>> {
        anyhow::bail!("Cannot verify Spring Boot processes on this platform")
    }
}

pub(super) async fn observe(
    group: u32,
    java: &Path,
    cwd: &Path,
    main: &str,
    marker: &str,
    executor: &BackgroundExecutor,
) -> Result<Option<Observed>> {
    async {
        let target = Target::new(group, java, cwd, main, marker).await?;
        Ok(target.snapshot(None).await?.map(Snapshot::observed))
    }
    .with_timeout(Duration::from_secs(3), executor)
    .await?
}

pub(super) fn validate_health_path(path: &str) -> Result<()> {
    ensure!(
        path.len() <= 256
            && path.ends_with("/health")
            && path
                .strip_prefix('/')
                .is_some_and(|path| path.split('/').all(|segment| {
                    !segment.is_empty()
                        && segment
                            .bytes()
                            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
                })),
        "Expected a local Spring Boot health path ending in /health"
    );
    Ok(())
}

pub(super) async fn health(
    group: u32,
    observed: (u32, u32),
    java: &Path,
    cwd: &Path,
    main: &str,
    marker: &str,
    port: u16,
    path: &str,
    executor: &BackgroundExecutor,
) -> Result<Health> {
    validate_health_path(path)?;
    async {
        const UNVERIFIED: &str = "Cannot verify the Spring Boot health listener";
        let target = Target::new(group, java, cwd, main, marker).await?;
        let listener = target.snapshot(None).await?.context(UNVERIFIED)?;
        ensure!(
            (listener.process.pid, listener.process.group) == observed && listener.can_probe(port),
            UNVERIFIED
        );

        // A LISTEN socket can be replaced or shared. Wait for this exact
        // connection to appear as an accepted descriptor in the original JVM
        // before sending any HTTP bytes, even for a wildcard listener.
        let stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).await?;
        let probe = Probe {
            server: port,
            client: stream.local_addr()?.port(),
        };
        loop {
            let current = target.snapshot(Some(probe)).await?.context(UNVERIFIED)?;
            ensure!(
                listener.process == current.process && current.can_probe(port),
                UNVERIFIED
            );
            if current.accepted {
                return request(stream, port, path).await;
            }
            executor.timer(Duration::from_millis(60)).await;
        }
    }
    .with_timeout(Duration::from_secs(5), executor)
    .await?
}

const RESPONSE_LIMIT: usize = 64 * 1024;

async fn request(mut stream: TcpStream, port: u16, path: &str) -> Result<Health> {
    let request = format!(
        "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAccept: application/json\r\nConnection: close\r\n\r\n"
    );
    stream.write_all(request.as_bytes()).await?;
    let mut response = Zeroizing::new(Vec::new());
    stream
        .take(RESPONSE_LIMIT as u64 + 1)
        .read_to_end(&mut response)
        .await?;
    Ok(parse_health(&response).unwrap_or_else(|| {
        log::warn!(
            "Unexpected Spring Boot health response ({} bytes)",
            response.len()
        );
        Health::Failed
    }))
}

fn parse_health(response: &[u8]) -> Option<Health> {
    if response.len() > RESPONSE_LIMIT {
        return None;
    }
    let mut headers = [httparse::EMPTY_HEADER; 64];
    let mut message = httparse::Response::new(&mut headers);
    let httparse::Status::Complete(offset) = message.parse(response).ok()? else {
        return None;
    };
    let code = message.code?;
    match code {
        401 | 403 => return Some(Health::Denied(code)),
        404 => return Some(Health::Unavailable),
        200 | 503 => {}
        _ => return None,
    }
    let mut decoded = Zeroizing::new(Vec::new());
    let body = crate::spring::json_body(
        message.headers,
        response.get(offset..)?,
        &mut decoded,
        &[
            "application/json",
            "application/vnd.spring-boot.actuator.v2+json",
            "application/vnd.spring-boot.actuator.v3+json",
        ],
    )?;
    #[derive(serde::Deserialize)]
    struct Root<'a> {
        status: &'a str,
    }
    let Root { status } = serde_json::from_slice(body).ok()?;
    match status {
        "UP" | "UNKNOWN" if code == 200 => Some(Health::Available(status.to_owned())),
        "DOWN" | "OUT_OF_SERVICE" => Some(Health::Available(status.to_owned())),
        _ => None,
    }
}

#[cfg(target_os = "macos")]
impl Target {
    async fn snapshot(&self, probe: Option<Probe>) -> Result<Option<Snapshot>> {
        const LSOF: &str = "/usr/sbin/lsof";
        if !in_session(self.group, self.group) {
            return Ok(None);
        }
        let mut groups = child_groups(self.group).await?;
        groups.push(self.group);
        let group_flag = format!(
            "-g{}",
            groups
                .iter()
                .map(u32::to_string)
                .collect::<Vec<_>>()
                .join(",")
        );
        let listing = query(
            LSOF,
            &["-nP", "-a", &group_flag, "-d", "cwd,txt", "-Fpgnf0"],
        )
        .await?;
        let mut selected = None;
        for process in self.candidates(std::str::from_utf8(&listing)?, &groups)? {
            if !in_session(process.pid, process.group) {
                continue;
            }
            // Never request environment variables, nor arguments for other
            // executables or working directories in a build's process group.
            let command = query(
                "/bin/ps",
                &[
                    "-ww",
                    "-p",
                    &process.pid.to_string(),
                    "-o",
                    "pgid=,command=",
                ],
            )
            .await?;
            let mut words = std::str::from_utf8(&command)?.split_ascii_whitespace();
            if words.next().and_then(|value| value.parse().ok()) == Some(process.group)
                && self.matches_command(words.skip(1), true)
            {
                ensure!(
                    selected.is_none(),
                    "Ambiguous Spring Boot application process"
                );
                selected = Some(process);
            }
        }
        let Some(process) = selected else {
            return Ok(None);
        };
        let (tcp, states) = match probe {
            Some(probe) => (
                format!("-iTCP:{}", probe.server),
                "-sTCP:LISTEN,ESTABLISHED",
            ),
            None => ("-iTCP".to_owned(), "-sTCP:LISTEN"),
        };
        let listing = query(
            LSOF,
            &[
                "-nP",
                "-a",
                &format!("-g{}", process.group),
                &format!("-p{}", process.pid),
                &tcp,
                states,
                "-FpgnfT",
            ],
        )
        .await?;
        if !in_session(process.pid, process.group)
            || (process.group != self.group
                && !child_groups(self.group).await?.contains(&process.group))
        {
            return Ok(None);
        }
        let mut snapshot = Snapshot::new(process);
        snapshot.lsof(std::str::from_utf8(&listing)?, probe)?;
        Ok(Some(snapshot))
    }
}

#[cfg(any(test, target_os = "macos"))]
impl Target {
    fn candidates(&self, listing: &str, groups: &[u32]) -> Result<Vec<Process>> {
        let mut matches = Vec::new();
        let mut process = None;
        let mut cwd = false;
        for record in listing.split("\0\n") {
            let Some((kind, value)) = record.split_once('\0') else {
                continue;
            };
            if let Some(pid) = kind.strip_prefix('p') {
                process = None;
                let Some(group) = value.strip_prefix('g') else {
                    continue;
                };
                let owner = Process {
                    pid: pid.parse()?,
                    group: group.parse()?,
                };
                process = (owner.pid > 1 && groups.contains(&owner.group)).then_some(owner);
                cwd = false;
            } else if let Some(path) = value.strip_prefix('n') {
                if kind == "fcwd" {
                    cwd = Path::new(path) == self.cwd;
                } else if kind == "ftxt"
                    && let Some(process) = process.take()
                    && cwd
                    && Path::new(path) == self.java
                {
                    // The first text entry is the executable. Later ones
                    // include libraries and memory-mapped files.
                    ensure!(matches.len() < 32, "Too many Spring Boot JVM candidates");
                    matches.push(process);
                }
            }
        }
        Ok(matches)
    }
}

#[cfg(any(test, target_os = "macos"))]
impl Snapshot {
    fn lsof(&mut self, listing: &str, probe: Option<Probe>) -> Result<()> {
        if listing.is_empty() {
            return Ok(());
        }
        let mut fields = listing.lines();
        ensure!(
            fields.next() == Some(format!("p{}", self.process.pid).as_str())
                && fields.next() == Some(format!("g{}", self.process.group).as_str()),
            "Spring Boot listener process changed"
        );
        let mut name = None;
        for field in fields {
            if let Some(value) = field.strip_prefix('n') {
                name = Some(value);
            } else if field.starts_with('f') {
                name = None;
            } else if field == "TST=LISTEN"
                && let Some(value) = name.take()
            {
                if let Some(port) = value.strip_prefix("*:") {
                    self.listen(SocketAddr::from((Ipv4Addr::UNSPECIFIED, port.parse()?)));
                } else if let Ok(address) = value.parse() {
                    self.listen(address);
                }
            } else if field == "TST=ESTABLISHED"
                && let Some(probe) = probe
                && let Some((local, peer)) = name.take().and_then(|name| name.split_once("->"))
                && let (Ok(local), Ok(peer)) = (local.parse(), peer.parse())
            {
                self.accepted |= probe.matches(local, peer);
            }
        }
        Ok(())
    }
}

#[cfg(target_os = "linux")]
impl Target {
    async fn snapshot(&self, probe: Option<Probe>) -> Result<Option<Snapshot>> {
        let target = self.clone();
        smol::unblock(move || target.proc_snapshot(Path::new("/proc"), probe)).await
    }
}

#[cfg(any(target_os = "linux", all(test, unix)))]
impl Target {
    fn proc_snapshot(&self, root: &Path, probe: Option<Probe>) -> Result<Option<Snapshot>> {
        use std::{fs, io::Read as _};
        let mut selected = None;
        for process in proc_tree(root, self.group)? {
            let directory = root.join(process.pid.to_string());
            if fs::read_link(directory.join("exe")).as_ref().ok() != Some(&self.java)
                || fs::read_link(directory.join("cwd")).as_ref().ok() != Some(&self.cwd)
            {
                continue;
            }
            let Ok(command) = fs::File::open(directory.join("cmdline")) else {
                continue;
            };
            let mut bytes = Zeroizing::new(Vec::new());
            command.take(1024 * 1024 + 1).read_to_end(&mut bytes)?;
            ensure!(
                bytes.len() <= 1024 * 1024,
                "Too much Spring Boot process information"
            );
            if let Ok(command) = std::str::from_utf8(&bytes)
                && self.matches_command(command.split_terminator('\0').skip(1), false)
            {
                ensure!(
                    selected.is_none(),
                    "Ambiguous Spring Boot application process"
                );
                selected = Some(process);
            }
        }
        let Some(process) = selected else {
            return Ok(None);
        };
        let mut snapshot = Snapshot::new(process);
        snapshot.proc_sockets(&root.join(process.pid.to_string()), probe)?;
        Ok(Some(snapshot))
    }
}

#[cfg(any(target_os = "linux", all(test, unix)))]
impl Snapshot {
    fn proc_sockets(&mut self, directory: &Path, probe: Option<Probe>) -> Result<()> {
        use std::{
            fs,
            io::{BufRead as _, BufReader, ErrorKind},
        };
        let mut sockets = BTreeSet::new();
        for (index, entry) in fs::read_dir(directory.join("fd"))?.enumerate() {
            ensure!(index < 32_768, "Too many Spring Boot file descriptors");
            if let Ok(path) = fs::read_link(entry?.path())
                && let Some(inode) = path
                    .to_str()
                    .and_then(|name| name.strip_prefix("socket:["))
                    .and_then(|name| name.strip_suffix(']'))
            {
                sockets.insert(inode.to_owned());
            }
        }
        if sockets.is_empty() {
            return Ok(());
        }
        for table in ["net/tcp", "net/tcp6"] {
            let file = match fs::File::open(directory.join(table)) {
                Ok(file) => file,
                Err(error) if error.kind() == ErrorKind::NotFound => continue,
                Err(error) => return Err(error.into()),
            };
            for (index, row) in BufReader::new(file).lines().enumerate() {
                ensure!(index < 65_536, "Too many TCP sockets to verify Spring Boot");
                let row = row?;
                let mut fields = row.split_ascii_whitespace();
                // The namespace table also contains unrelated processes.
                // Only decode addresses for a socket held by the selected PID.
                if !fields
                    .clone()
                    .nth(9)
                    .is_some_and(|inode| sockets.contains(inode))
                {
                    continue;
                }
                let Some(local) = fields.nth(1).and_then(proc_address) else {
                    continue;
                };
                let remote = fields.next();
                match fields.next() {
                    Some("0A") => self.listen(local),
                    Some("01") => {
                        if let Some(probe) = probe
                            && let Some(peer) = remote.and_then(proc_address)
                        {
                            self.accepted |= probe.matches(local, peer);
                        }
                    }
                    _ => {}
                }
            }
        }
        Ok(())
    }
}

#[cfg(any(target_os = "linux", all(test, unix)))]
fn proc_address(value: &str) -> Option<SocketAddr> {
    let (host, port) = value.split_once(':')?;
    let port = u16::from_str_radix(port, 16).ok()?;
    // Each word in /proc/net/tcp{,6} is printed in native byte order.
    fn word(value: &str) -> Option<[u8; 4]> {
        Some(u32::from_str_radix(value, 16).ok()?.to_ne_bytes())
    }
    match host.len() {
        8 => Some(SocketAddr::from((word(host)?, port))),
        32 => {
            let mut address = [0; 16];
            for (part, chunk) in host
                .as_bytes()
                .chunks_exact(8)
                .zip(address.chunks_exact_mut(4))
            {
                chunk.copy_from_slice(&word(std::str::from_utf8(part).ok()?)?);
            }
            Some(SocketAddr::from((address, port)))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target() -> Target {
        Target {
            group: 10,
            java: "/jdk/bin/java".into(),
            cwd: "/project with space".into(),
            main: "example.Main".into(),
            marker: "-Dluma.boot.run=0123456789abcdef0123456789abcdef".into(),
        }
    }

    #[test]
    fn vm_marker_and_main_must_be_separate_from_launcher_and_application_arguments() {
        let target = target();
        let marker = target.marker.as_str();
        let main = target.main.as_str();
        assert!(target.matches_command(
            [marker, "-cp", "/a b/classes", main, "--test"].into_iter(),
            false
        ));
        assert!(target.matches_command([marker, "-cp", "/a", "b/classes", main].into_iter(), true));
        for wrong in [
            vec![main, marker],
            vec!["-Dluma.boot.run=short", main],
            vec![marker, "-jar", "other.jar", main],
            vec!["org.gradle.wrapper.GradleWrapperMain", marker, main],
            vec![
                "org.codehaus.plexus.classworlds.launcher.Launcher",
                marker,
                main,
            ],
            vec![
                "-Dspring-boot.run.jvmArguments=",
                marker,
                "-Dspring-boot.run.main-class=example.Main",
            ],
            vec![marker, "example.Other", main],
            vec!["example.Other", marker, main],
            vec![marker, "-cp", main, "example.Other"],
        ] {
            assert!(!target.matches_command(wrong.iter().copied(), false));
            assert!(!target.matches_command(wrong.into_iter(), true));
        }
    }

    #[test]
    fn only_local_health_paths_are_accepted() {
        for path in ["/health", "/actuator/health", "/my-app/API_v2/health"] {
            assert!(validate_health_path(path).is_ok());
        }
        for path in [
            "http://localhost/health",
            "//localhost/health",
            "health",
            "/actuator/env",
            "/../health",
            "/a//health",
            "/a%2f/health",
            "/x\\/health",
            "/;x/health",
            "/health?next=/health",
            "/#fragment/health",
            "/health\r\nHost: other/health",
            "/actuator/health/details",
            "/health\0/health",
        ] {
            assert!(validate_health_path(path).is_err(), "{path:?}");
        }
        assert!(validate_health_path(&format!("/{}/health", "x".repeat(256))).is_err());
    }

    #[test]
    fn macos_requires_group_executable_cwd_and_an_exact_accepted_connection() -> Result<()> {
        let target = target();
        let paths = concat!(
            "p10\0g10\0\nfcwd\0n/project with space\0\nftxt\0n/jdk/bin/java\0\n",
            "p12\0g20\0\nfcwd\0n/project with space\0\nftxt\0n/jdk/bin/java\0\n",
            "p13\0g10\0\nfcwd\0n/other\0\nftxt\0n/jdk/bin/java\0\n",
            "p14\0g10\0\nfcwd\0n/project with space\0\nftxt\0n/other\0\nftxt\0n/jdk/bin/java\0\n"
        );
        let candidates = target.candidates(paths, &[10])?;
        assert_eq!(candidates.len(), 1);
        let mut snapshot = Snapshot::new(*candidates.first().context("Missing JVM")?);
        snapshot.lsof("", None)?;
        assert!(snapshot.listeners.is_empty());
        assert!(
            snapshot
                .lsof("p12\ng10\nf3\nn*:8080\nTST=LISTEN\n", None)
                .is_err()
        );
        let probe = Probe {
            server: 8080,
            client: 40000,
        };
        snapshot.lsof(
            concat!(
                "p10\ng10\nf3\nn*:8080\nTST=LISTEN\n",
                "f4\nn127.0.0.1:8080\nTST=LISTEN\n",
                "f5\nn[::1]:9090\nTST=LISTEN\n",
                "f6\nn192.0.2.1:10000\nTST=LISTEN\n",
                "f7\nn127.0.0.1:40000->127.0.0.1:8080\nTST=ESTABLISHED\n",
                "f8\nn127.0.0.1:8080->127.0.0.1:41000\nTST=ESTABLISHED\n"
            ),
            Some(probe),
        )?;
        assert!(snapshot.can_probe(8080));
        assert!(!snapshot.can_probe(9090));
        assert!(!snapshot.accepted);
        snapshot.lsof(
            "p10\ng10\nf8\nn127.0.0.1:8080->127.0.0.1:40000\nTST=ESTABLISHED\n",
            Some(probe),
        )?;
        assert!(snapshot.accepted);
        assert_eq!(snapshot.observed().ports, [8080, 9090]);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn linux_follows_owned_gradle_session_and_matches_socket_inodes() -> Result<()> {
        use std::{fs, os::unix::fs::symlink};
        let target = target();
        let temporary = tempfile::tempdir()?;
        let root = temporary.path();
        for (pid, parent, group, children) in
            [(10, 1, 10, "12"), (12, 10, 12, "14"), (14, 12, 12, "")]
        {
            let directory = root.join(pid.to_string());
            fs::create_dir_all(directory.join("task/1"))?;
            fs::write(
                directory.join("stat"),
                format!("{pid} (java) S {parent} {group} {group}"),
            )?;
            fs::write(directory.join("task/1/children"), children)?;
        }
        let jvm = root.join("14");
        fs::create_dir_all(jvm.join("fd"))?;
        fs::create_dir_all(jvm.join("net"))?;
        symlink(&target.java, jvm.join("exe"))?;
        symlink(&target.cwd, jvm.join("cwd"))?;
        fs::write(
            jvm.join("cmdline"),
            format!("java\0{}\0{}\0", target.marker, target.main),
        )?;
        symlink("socket:[71]", jvm.join("fd/3"))?;
        symlink("socket:[72]", jvm.join("fd/4"))?;
        let local = format!("{:08X}", u32::from_ne_bytes(Ipv4Addr::LOCALHOST.octets()));
        let mapped = format!(
            "0000000000000000{:08X}{local}",
            u32::from_ne_bytes([0, 0, 255, 255])
        );
        fs::write(
            jvm.join("net/tcp"),
            concat!(
                "0: 00000000:1F90 ignored 0A a b c d e 71\n",
                "1: 00000000:1F91 ignored 0A a b c d e 73\n"
            ),
        )?;
        fs::write(
            jvm.join("net/tcp6"),
            format!("0: {mapped}:1F90 {mapped}:9C40 01 a b c d e 72\n"),
        )?;
        let probe = Some(Probe {
            server: 8080,
            client: 40000,
        });
        let snapshot = target.proc_snapshot(root, probe)?.context("Missing JVM")?;
        assert!(snapshot.accepted && snapshot.can_probe(8080));
        let observed = snapshot.observed();
        assert_eq!((observed.pid, observed.group), (14, 12));
        assert_eq!(observed.ports, [8080]);
        fs::write(root.join("12/stat"), "12 (java) S 99 12 12")?;
        assert!(target.proc_snapshot(root, probe)?.is_none());
        fs::write(root.join("12/stat"), "12 (java) S 10 12 10")?;
        assert!(target.proc_snapshot(root, probe)?.is_none());
        Ok(())
    }

    #[test]
    fn truncated_health_never_reports_up_from_an_early_chunk() {
        let truncated = b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\nf\r\n{\"status\":\"UP\"}\r\n61\r\npartial";
        assert_eq!(parse_health(truncated), None);
    }

    #[test]
    fn health_only_returns_a_standard_root_status() {
        let response = |code, body: &str| {
            let message = format!(
                "HTTP/1.1 {code} Response\r\n\
                 Content-Type: application/vnd.spring-boot.actuator.v3+json; charset=UTF-8\r\n\
                 Content-Length: {}\r\n\r\n{body}",
                body.len()
            );
            parse_health(message.as_bytes())
        };
        assert_eq!(response(401, ""), Some(Health::Denied(401)));
        assert_eq!(response(403, ""), Some(Health::Denied(403)));
        assert_eq!(response(404, ""), Some(Health::Unavailable));
        assert_eq!(
            response(503, r#"{"status":"DOWN","details":{"status":"UP"}}"#),
            Some(Health::Available("DOWN".into()))
        );
        assert_eq!(
            response(503, r#"{"status":"OUT_OF_SERVICE"}"#),
            Some(Health::Available("OUT_OF_SERVICE".into()))
        );
        for (code, body) in [
            (302, r#"{"status":"UP"}"#),
            (503, r#"{"status":"UP"}"#),
            (200, r#"{"error":{"status":"UP"}}"#),
            (200, r#"{"status":500}"#),
            (200, r#"{"status":"custom"}"#),
            (200, r#"{"status":"UP","status":"DOWN"}"#),
            (200, "<html>Login</html>"),
        ] {
            assert_eq!(response(code, body), None);
        }
        assert_eq!(response(200, &"x".repeat(RESPONSE_LIMIT)), None);
        for headers in [
            "Content-Type: text/html",
            "Content-Length: 3",
            "Transfer-Encoding: chunked",
            "Content-Encoding: gzip",
        ] {
            let message = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n{headers}\r\n\r\n{{\"status\":\"UP\"}}"
            );
            assert_eq!(parse_health(message.as_bytes()), None);
        }
    }

    #[test]
    fn loopback_sends_one_credential_free_get_and_never_retries_or_follows_redirects() -> Result<()>
    {
        smol::block_on(async {
            let listener = smol::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
            let redirect = smol::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
            let address = listener.local_addr()?;
            let location = format!("Location: http://{}/other\r\n", redirect.local_addr()?);
            let expected_request = format!(
                "GET /actuator/health HTTP/1.1\r\nHost: {address}\r\nAccept: application/json\r\nConnection: close\r\n\r\n"
            );
            let reply = |code, extra: &str, status: &str| {
                let body = format!(r#"{{"status":"{status}","details":"fixture-only"}}"#);
                format!(
                    "HTTP/1.1 {code} Test\r\n{extra}Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                )
            };
            let chunked = concat!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n",
                "a\r\n{\"status\":\r\n5\r\n\"UP\"}\r\n0\r\n\r\n"
            );
            for (response, expected) in [
                (chunked.to_owned(), Health::Available("UP".into())),
                (
                    reply(401, "WWW-Authenticate: Basic realm=\"test\"\r\n", "UP"),
                    Health::Denied(401),
                ),
                (reply(403, "", "UP"), Health::Denied(403)),
                (reply(404, "", "UP"), Health::Unavailable),
                (reply(302, &location, "UP"), Health::Failed),
                (reply(503, "", "DOWN"), Health::Available("DOWN".into())),
            ] {
                let stream = TcpStream::connect(address).await?;
                let (mut peer, client) = listener.accept().await?;
                let probe = Probe {
                    server: address.port(),
                    client: stream.local_addr()?.port(),
                };
                assert!(probe.matches(peer.local_addr()?, client));
                let server = async move {
                    let mut sent = Vec::new();
                    while !sent.ends_with(b"\r\n\r\n") {
                        ensure!(sent.len() < 1024);
                        let mut byte = [0];
                        peer.read_exact(&mut byte).await?;
                        sent.extend_from_slice(&byte);
                    }
                    peer.write_all(response.as_bytes()).await?;
                    peer.shutdown(std::net::Shutdown::Write)?;
                    peer.read_to_end(&mut sent).await?;
                    anyhow::Ok(sent)
                };
                let exchange = async {
                    let (result, sent) = smol::future::zip(
                        request(stream, address.port(), "/actuator/health"),
                        server,
                    )
                    .await;
                    anyhow::Ok((result?, sent?))
                };
                let retry = async {
                    smol::future::or(listener.accept(), redirect.accept()).await?;
                    anyhow::bail!("Unexpected second connection")
                };
                let (result, sent) = smol::future::or(exchange, retry).await?;
                assert!(smol::future::poll_once(redirect.accept()).await.is_none());
                assert!(smol::future::poll_once(listener.accept()).await.is_none());
                assert_eq!(sent, expected_request.as_bytes());
                assert_eq!(result, expected);
                assert!(!format!("{result:?}").contains("fixture-only"));
            }
            Ok(())
        })
    }
}
