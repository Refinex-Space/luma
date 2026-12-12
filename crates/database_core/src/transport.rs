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
                    cfg!(any(target_os = "macos", target_os = "linux"))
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
                    !source.tls && matches!(source.host.as_str(), "127.0.0.1" | "localhost"),
                    "SSH requires a database on the SSH server's loopback interface"
                );
            }
            Self::Cluster { .. } => {
                ensure!(
                    source.engine == Engine::Redis && source.database == "0",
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
                ensure!(
                    valid_host(host) && (source.tls || matches!(host, "127.0.0.1" | "localhost")),
                    "Invalid cluster node or missing TLS"
                );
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
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    tunnel: Option<local::Tunnel>,
}

impl Endpoint {
    pub(crate) fn socket(&self) -> Option<&Path> {
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        if let Some(tunnel) = &self.tunnel {
            return Some(&tunnel.socket);
        }
        None
    }
}

pub(crate) async fn open(source: &Source) -> Result<Endpoint> {
    if matches!(source.route, Route::Ssh { .. }) {
        source.validate()?;
    }
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    let tunnel = if let Route::Ssh { host, port, user } = &source.route {
        Some(local::open(source, host, *port, user)?)
    } else {
        None
    };
    Ok(Endpoint {
        source: source.clone(),
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        tunnel,
    })
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
mod local {
    use super::*;
    use std::{os::unix::fs::PermissionsExt, path::PathBuf, process::Stdio};
    use tokio::{
        net::{UnixListener, UnixStream},
        process::Command,
        task::JoinHandle,
    };

    pub(super) struct Tunnel {
        pub(super) socket: PathBuf,
        _directory: tempfile::TempDir,
        forward: JoinHandle<std::io::Result<()>>,
    }

    impl Drop for Tunnel {
        fn drop(&mut self) {
            self.forward.abort();
        }
    }

    pub(super) fn bind(source: &Source) -> Result<(tempfile::TempDir, PathBuf, UnixListener)> {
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
        let listener = UnixListener::bind(&socket)?;
        Ok((directory, socket, listener))
    }

    pub(super) async fn accept(listener: UnixListener) -> std::io::Result<UnixStream> {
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
        let (directory, socket, listener) = bind(source)?;
        let mut command = Command::new("ssh");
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
        forward(command, directory, socket, listener)
    }

    pub(super) fn forward(
        mut command: Command,
        directory: tempfile::TempDir,
        socket: PathBuf,
        listener: UnixListener,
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
            socket,
            _directory: directory,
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
            tls: false,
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
                cfg!(any(target_os = "macos", target_os = "linux"))
            );
        }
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
            tunnel: Some(forward),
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
