use crate::{Engine, Source};
use anyhow::{Context as _, Result, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::Path;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum Route {
    #[default]
    Direct,
    Ssh {
        host: String,
        port: u16,
        user: String,
    },
    Cluster {
        peers: String,
    },
}

fn valid_host(host: &str) -> bool {
    !host.is_empty()
        && host.len() <= 253
        && !host.starts_with('-')
        && host
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b".-".contains(&byte))
}

impl Route {
    pub(super) fn validate(&self, source: &Source) -> Result<()> {
        match self {
            Self::Direct => {}
            Self::Ssh { host, port, user } => {
                ensure!(
                    cfg!(any(target_os = "macos", target_os = "linux", windows))
                        && matches!(
                            source.engine,
                            Engine::Mysql | Engine::Mariadb | Engine::Postgres | Engine::Redis
                        ),
                    "SSH is unavailable for this platform or data source"
                );
                ensure!(
                    valid_host(host)
                        && *port != 0
                        && !user.is_empty()
                        && user.len() <= 128
                        && !user.starts_with('-')
                        && user
                            .bytes()
                            .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte)),
                    "Invalid SSH server or user"
                );
                // The SSH destination is the remote loopback interface, not a TLS hostname.
                ensure!(
                    source.tls == crate::TlsMode::Disabled
                        && matches!(source.host.as_str(), "127.0.0.1" | "localhost"),
                    "SSH requires a database on the SSH server's loopback interface"
                );
            }
            Self::Cluster { .. } => {
                ensure!(
                    source.engine == Engine::Redis && matches!(source.database.as_str(), "" | "0"),
                    "Redis Cluster requires database 0"
                );
                self.nodes(source)?;
            }
        }
        Ok(())
    }

    pub(super) fn nodes(&self, source: &Source) -> Result<Vec<(String, u16)>> {
        let mut nodes = vec![(source.host.clone(), source.port)];
        if let Self::Cluster { peers } = self {
            ensure!(peers.len() <= 4096, "Too many cluster nodes");
            for entry in peers
                .split(',')
                .map(str::trim)
                .filter(|entry| !entry.is_empty())
            {
                let (host, port) = entry
                    .rsplit_once(':')
                    .context("Enter cluster nodes as host:port")?;
                let port = port
                    .parse::<u16>()
                    .ok()
                    .filter(|port| *port != 0)
                    .context("Invalid cluster port")?;
                ensure!(valid_host(host), "Invalid cluster node");
                let node = (host.to_string(), port);
                if !nodes.contains(&node) {
                    nodes.push(node);
                }
            }
            ensure!(
                (2..=32).contains(&nodes.len()),
                "List the other Redis primary nodes"
            );
        }
        Ok(nodes)
    }

    pub(super) fn bind(&self, digest: &mut Sha256) {
        match self {
            Self::Direct => {}
            Self::Ssh { host, port, user } => digest.update(format!("ssh:{user}@{host}:{port}")),
            Self::Cluster { peers } => digest.update(format!("cluster:{peers}")),
        }
    }
}

pub(crate) struct Endpoint {
    pub source: Source,
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    _tunnel: Option<local::Tunnel>,
}

impl Endpoint {
    pub(crate) fn socket(&self) -> Option<&Path> {
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        if let Some(tunnel) = &self._tunnel {
            return Some(&tunnel.socket);
        }
        None
    }
}

pub(crate) async fn open(source: &Source) -> Result<Endpoint> {
    if matches!(source.route, Route::Ssh { .. }) {
        source.validate()?;
    }
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    let tunnel = if let Route::Ssh { host, port, user } = &source.route {
        Some(local::open(source, host, *port, user)?)
    } else {
        None
    };
    let source = source.clone();
    #[cfg(windows)]
    let source = if let Some(tunnel) = &tunnel {
        Source {
            host: "127.0.0.1".into(),
            port: tunnel.listener.local_addr()?.port(),
            ..source
        }
    } else {
        source
    };
    Ok(Endpoint {
        source,
        #[cfg(any(target_os = "macos", target_os = "linux", windows))]
        _tunnel: tunnel,
    })
}

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
mod local {
    use super::*;
    #[cfg(windows)]
    use loopback::Listener;
    #[cfg(windows)]
    pub(super) use loopback::{accept, bind};
    use std::process::Stdio;
    #[cfg(unix)]
    use std::{os::unix::fs::PermissionsExt, path::PathBuf};
    #[cfg(unix)]
    use tokio::net::{UnixListener as Listener, UnixStream};
    use tokio::{process::Command, task::JoinHandle};

    pub(super) struct Tunnel {
        #[cfg(unix)]
        pub(super) socket: PathBuf,
        #[cfg(unix)]
        _directory: tempfile::TempDir,
        // Keep the port reserved even if forwarding fails before the driver connects.
        #[cfg(windows)]
        pub(super) listener: Listener,
        forward: JoinHandle<std::io::Result<()>>,
    }

    impl Drop for Tunnel {
        fn drop(&mut self) {
            self.forward.abort();
        }
    }

    #[cfg(windows)]
    mod loopback {
        use std::{
            ffi::OsString,
            io,
            mem::offset_of,
            net::Ipv4Addr,
            os::windows::{ffi::OsStringExt, io::AsRawSocket},
            path::PathBuf,
            sync::Arc,
        };
        use tokio::{
            net::{TcpListener, TcpSocket, TcpStream},
            process::Command,
        };
        use windows::Win32::{
            Foundation::{ERROR_INSUFFICIENT_BUFFER, NO_ERROR},
            NetworkManagement::IpHelper::{
                GetTcpTable2, MIB_TCP_STATE_ESTAB, MIB_TCPROW2, MIB_TCPTABLE2,
            },
            Networking::WinSock::{
                SO_EXCLUSIVEADDRUSE, SOCKET, SOL_SOCKET, WSAGetLastError, setsockopt,
            },
            System::{SystemInformation::GetSystemDirectoryW, Threading::CREATE_NO_WINDOW},
        };

        pub(in crate::transport) type Listener = Arc<TcpListener>;

        pub(super) fn ssh_command() -> io::Result<Command> {
            // A PATH lookup could run an executable from the opened workspace.
            let mut buffer = [0u16; 260];
            let length = unsafe { GetSystemDirectoryW(Some(&mut buffer)) } as usize;
            if length == 0 {
                return Err(io::Error::last_os_error());
            }
            let directory = buffer
                .get(..length)
                .ok_or_else(|| io::Error::other("Invalid system directory"))?;
            let path = PathBuf::from(OsString::from_wide(directory))
                .join("OpenSSH")
                .join("ssh.exe");
            let mut command = Command::new(path);
            command.creation_flags(CREATE_NO_WINDOW.0);
            Ok(command)
        }

        pub(in crate::transport) fn bind() -> io::Result<Listener> {
            let socket = TcpSocket::new_v4()?;
            // Without exclusive binding a second process could reuse the port
            // and receive the driver's credentials before we can check its PID.
            let status = unsafe {
                setsockopt(
                    SOCKET(socket.as_raw_socket() as usize),
                    SOL_SOCKET,
                    SO_EXCLUSIVEADDRUSE,
                    Some(&1i32.to_ne_bytes()),
                )
            };
            if status != 0 {
                return Err(io::Error::from_raw_os_error(unsafe { WSAGetLastError() }.0));
            }
            socket.bind((Ipv4Addr::LOCALHOST, 0).into())?;
            Ok(Arc::new(socket.listen(8)?))
        }

        fn owned_by_driver(client: u16, server: u16) -> io::Result<bool> {
            let mut buffer = vec![MIB_TCPTABLE2::default(); 128];
            let mut size = size_of_val(buffer.as_slice()) as u32;
            for _ in 0..4 {
                // The table may grow between the sizing call and the actual read.
                let status = unsafe { GetTcpTable2(Some(buffer.as_mut_ptr()), &mut size, false) };
                if status == ERROR_INSUFFICIENT_BUFFER.0 {
                    buffer.resize(
                        (size as usize).div_ceil(size_of::<MIB_TCPTABLE2>()),
                        MIB_TCPTABLE2::default(),
                    );
                    continue;
                }
                if status != NO_ERROR.0 {
                    return Err(io::Error::from_raw_os_error(status as i32));
                }
                let table = buffer.first().ok_or(io::ErrorKind::InvalidData)?;
                let count = table.dwNumEntries as usize;
                let offset = offset_of!(MIB_TCPTABLE2, table);
                let available = size_of_val(buffer.as_slice()) - offset;
                if count > available / size_of::<MIB_TCPROW2>() {
                    return Err(io::ErrorKind::InvalidData.into());
                }
                // The Windows ABI declares a one-element trailing array. The
                // aligned allocation above holds the entire checked row count.
                let rows = unsafe {
                    std::slice::from_raw_parts(
                        buffer.as_ptr().byte_add(offset).cast::<MIB_TCPROW2>(),
                        count,
                    )
                };
                let localhost = u32::from_ne_bytes(Ipv4Addr::LOCALHOST.octets());
                return Ok(rows.iter().any(|row| {
                    row.dwState == MIB_TCP_STATE_ESTAB.0 as u32
                        && row.dwLocalAddr == localhost
                        && row.dwRemoteAddr == localhost
                        && u16::from_be(row.dwLocalPort as u16) == client
                        && u16::from_be(row.dwRemotePort as u16) == server
                        && row.dwOwningPid == std::process::id()
                }));
            }
            Err(io::Error::other("Cannot verify SSH client process"))
        }

        pub(in crate::transport) async fn accept(listener: Listener) -> io::Result<TcpStream> {
            let server = listener.local_addr()?.port();
            loop {
                let (stream, peer) = listener.accept().await?;
                if peer.ip() == Ipv4Addr::LOCALHOST
                    && tokio::task::spawn_blocking(move || owned_by_driver(peer.port(), server))
                        .await??
                {
                    return Ok(stream);
                }
            }
        }
    }

    #[cfg(unix)]
    pub(super) fn bind(source: &Source) -> Result<(tempfile::TempDir, PathBuf, Listener)> {
        let directory = tempfile::Builder::new()
            .prefix("ldb-")
            .rand_bytes(16)
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir()?;
        ensure!(
            directory.path().metadata()?.permissions().mode() & 0o777 == 0o700,
            "Cannot secure the SSH socket directory"
        );
        let socket = if source.engine == Engine::Postgres {
            directory.path().join(format!(".s.PGSQL.{}", source.port))
        } else {
            directory.path().join("db")
        };
        let listener = Listener::bind(&socket)?;
        Ok((directory, socket, listener))
    }

    #[cfg(unix)]
    pub(super) async fn accept(listener: Listener) -> std::io::Result<UnixStream> {
        loop {
            let (stream, _) = listener.accept().await?;
            // File permissions alone do not distinguish another process owned by
            // the same user from the database driver running in this process.
            if stream
                .peer_cred()?
                .pid()
                .and_then(|pid| u32::try_from(pid).ok())
                == Some(std::process::id())
            {
                return Ok(stream);
            }
        }
    }

    pub(super) fn open(source: &Source, host: &str, port: u16, user: &str) -> Result<Tunnel> {
        #[cfg(unix)]
        let mut command = Command::new("ssh");
        #[cfg(windows)]
        let mut command = loopback::ssh_command()?;
        command.args([
            "-F",
            "none",
            "-T",
            "-oBatchMode=yes",
            "-oStrictHostKeyChecking=yes",
            "-oUpdateHostKeys=no",
            "-oForwardAgent=no",
            "-oIdentityFile=none",
            "-oPreferredAuthentications=publickey",
            "-oConnectTimeout=6",
            "-oServerAliveInterval=15",
            "-oServerAliveCountMax=2",
        ]);
        #[cfg(test)]
        if let Ok(known_hosts) = std::env::var("LUMA_DATABASE_TEST_KNOWN_HOSTS") {
            command
                .arg("-o")
                .arg(format!("UserKnownHostsFile={known_hosts}"))
                .arg("-oGlobalKnownHostsFile=none");
        }
        command
            .arg("-p")
            .arg(port.to_string())
            .arg("-l")
            .arg(user)
            .arg("-W")
            .arg(format!("127.0.0.1:{}", source.port))
            .arg("--")
            .arg(host);
        #[cfg(unix)]
        {
            let (directory, socket, listener) = bind(source)?;
            forward(command, directory, socket, listener)
        }
        #[cfg(windows)]
        forward(command, bind()?)
    }

    pub(super) fn forward(
        mut command: Command,
        #[cfg(unix)] directory: tempfile::TempDir,
        #[cfg(unix)] socket: PathBuf,
        listener: Listener,
    ) -> Result<Tunnel> {
        command
            .kill_on_drop(true)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());

        let mut child = command.spawn().context("Cannot start OpenSSH")?;
        let mut reader = child.stdout.take().context("No SSH output")?;
        let mut writer = child.stdin.take().context("No SSH input")?;
        // The same abort handle owns accept, the SSH child and both directions
        // of the forwarding stream, including during an open manual transaction.
        #[cfg(windows)]
        let reserved = listener.clone();
        let forward = tokio::spawn(async move {
            let stream = accept(listener).await?;
            let (mut incoming, mut outgoing) = stream.into_split();
            tokio::select! {
                sent = tokio::io::copy(&mut incoming, &mut writer) => sent.map(|_|()),
                received = tokio::io::copy(&mut reader, &mut outgoing) => received.map(|_|()),
                exit = child.wait() => exit.map(|_|()),
            }
        });
        Ok(Tunnel {
            #[cfg(unix)]
            socket,
            #[cfg(unix)]
            _directory: directory,
            #[cfg(windows)]
            listener: reserved,
            forward,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn source(engine: Engine) -> Source {
        Source {
            id: uuid::Uuid::new_v4(),
            name: "SSH fixture".into(),
            engine,
            host: "127.0.0.1".into(),
            port: engine.port(),
            user: "luma".into(),
            database: "0".into(),
            read_only: true,
            tls: false.into(),
            ca_cert: String::new(),
            production: false,
            route: Route::Ssh {
                host: "127.0.0.1".into(),
                port: 22,
                user: "fixture".into(),
            },
        }
    }

    #[test]
    fn ssh_requires_a_supported_private_socket_and_driver() {
        for engine in [Engine::Sqlite, Engine::Elasticsearch] {
            let source = source(engine);
            assert!(source.route.validate(&source).is_err(), "{engine:?}");
        }
        for engine in [
            Engine::Postgres,
            Engine::Mysql,
            Engine::Mariadb,
            Engine::Redis,
        ] {
            let source = source(engine);
            assert_eq!(
                source.route.validate(&source).is_ok(),
                cfg!(any(target_os = "macos", target_os = "linux", windows))
            );
        }
    }

    #[test]
    fn ssh_rejects_remote_targets_tls_and_option_injection() {
        let mut target = source(Engine::Postgres);
        target.host = "db.example".into();
        assert!(target.route.validate(&target).is_err());
        target.host = "localhost".into();
        target.tls = true.into();
        assert!(target.route.validate(&target).is_err());
        target.tls = false.into();
        for (host, user) in [("-Fconfig", "test"), ("example", "-v"), ("a b", "test")] {
            target.route = Route::Ssh {
                host: host.into(),
                port: 22,
                user: user.into(),
            };
            assert!(target.route.validate(&target).is_err());
        }
    }

    #[test]
    fn cluster_allows_explicit_plaintext_peers_only() -> Result<()> {
        let mut target = source(Engine::Redis);
        target.route = Route::Cluster {
            peers: "redis-2.example:6379".into(),
        };
        target.route.validate(&target)?;
        target.database.clear();
        target.route.validate(&target)?;
        assert_eq!(
            target.route.nodes(&target)?,
            vec![
                (target.host.clone(), target.port),
                ("redis-2.example".into(), 6379)
            ]
        );
        for peer in [
            "redis://host:6379",
            "host:0",
            "host:65536",
            "-host:6379",
            "user@host:6379",
        ] {
            target.route = Route::Cluster { peers: peer.into() };
            assert!(target.route.validate(&target).is_err(), "{peer}");
        }
        Ok(())
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn windows_loopback_rejects_foreign_clients() -> Result<()> {
        use std::{net::Ipv4Addr, time::Duration};
        use tokio::{
            io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
            net::TcpStream,
            process::Command,
            time::timeout,
        };

        const PROBE: &str = "LUMA_DATABASE_TEST_PEER_PORT";
        const ECHO: &str = "LUMA_DATABASE_TEST_ECHO";
        const TEST: &str = "transport::tests::windows_loopback_rejects_foreign_clients";
        if std::env::var_os(ECHO).is_some() {
            std::io::copy(&mut std::io::stdin(), &mut std::io::stdout())?;
            return Ok(());
        }
        if let Ok(port) = std::env::var(PROBE) {
            let mut client =
                TcpStream::connect((Ipv4Addr::LOCALHOST, port.parse::<u16>()?)).await?;
            let mut byte = [0; 1];
            assert_eq!(
                timeout(Duration::from_secs(5), client.read(&mut byte)).await??,
                0
            );
            return Ok(());
        }

        let listener = local::bind()?;
        let address = listener.local_addr()?;
        assert_eq!(address.ip(), Ipv4Addr::LOCALHOST);
        assert_ne!(address.port(), 0);
        let rival = tokio::net::TcpSocket::new_v4()?;
        rival.set_reuseaddr(true)?;
        assert!(rival.bind(address).is_err());
        let mut echo = Command::new(std::env::current_exe()?);
        echo.args(["--exact", TEST]).env(ECHO, "1");
        let tunnel = local::forward(echo, listener)?;
        let probe = Command::new(std::env::current_exe()?)
            .args(["--exact", TEST])
            .env(PROBE, address.port().to_string())
            .kill_on_drop(true)
            .output()
            .await?;
        assert!(
            probe.status.success() && String::from_utf8_lossy(&probe.stdout).contains("1 passed")
        );
        let mut client = BufReader::new(TcpStream::connect(address).await?);
        client.write_all(b"ok\n").await?;
        // The child test harness also emits its own status lines.
        let mut response = String::new();
        timeout(Duration::from_secs(5), async {
            while !response.ends_with("ok\n") {
                ensure!(
                    client.read_line(&mut response).await? > 0,
                    "SSH stream closed"
                );
            }
            anyhow::Ok(())
        })
        .await??;
        drop(tunnel);
        let mut byte = [0; 1];
        assert_eq!(
            timeout(Duration::from_secs(5), client.read(&mut byte)).await??,
            0
        );
        Ok(())
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[tokio::test]
    async fn private_socket_checks_pid_and_closes_with_endpoint() -> Result<()> {
        use std::{os::unix::fs::PermissionsExt, time::Duration};
        use tokio::{
            io::{AsyncReadExt, AsyncWriteExt},
            net::UnixStream,
            process::Command,
            time::timeout,
        };

        const PROBE: &str = "LUMA_DATABASE_TEST_PEER_SOCKET";
        if let Some(socket) = std::env::var_os(PROBE) {
            let mut rejected = UnixStream::connect(socket).await?;
            let mut byte = [0; 1];
            assert_eq!(
                timeout(Duration::from_secs(3), rejected.read(&mut byte)).await??,
                0
            );
            return Ok(());
        }

        let source = source(Engine::Postgres);
        let (directory, socket, listener) = local::bind(&source)?;
        assert_eq!(
            directory.path().metadata()?.permissions().mode() & 0o777,
            0o700
        );
        assert!(socket.ends_with(".s.PGSQL.5432"));
        // Exercise only the forwarding channel here. The route suite separately
        // exercises host verification and authentication with a real SSH server.
        let forward = local::forward(Command::new("cat"), directory, socket.clone(), listener)?;
        let endpoint = Endpoint {
            source,
            _tunnel: Some(forward),
        };
        let probe = Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "transport::tests::private_socket_checks_pid_and_closes_with_endpoint",
            ])
            .env_clear()
            .env(PROBE, &socket)
            .kill_on_drop(true)
            .output()
            .await?;
        assert!(
            probe.status.success() && String::from_utf8_lossy(&probe.stdout).contains("1 passed")
        );
        let mut client = UnixStream::connect(&socket).await?;
        client.write_all(b"ok").await?;
        let mut bytes = [0; 2];
        timeout(Duration::from_secs(3), client.read_exact(&mut bytes)).await??;
        assert_eq!(&bytes, b"ok");
        drop(endpoint);
        assert!(!socket.try_exists()?);
        assert_eq!(
            timeout(Duration::from_secs(3), client.read(&mut bytes)).await??,
            0
        );
        Ok(())
    }
}
