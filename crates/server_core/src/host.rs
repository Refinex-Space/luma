use anyhow::{Context as _, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    net::Ipv6Addr,
    path::{Path, PathBuf},
};
use uuid::Uuid;

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default, Debug)]
#[serde(rename_all = "snake_case")]
pub enum Auth {
    #[default]
    Automatic,
    Password,
    Agent,
    Key,
    Certificate,
    Alias,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default, Debug)]
pub enum Direction {
    #[default]
    Local,
    Remote,
    Dynamic,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tunnel {
    pub direction: Direction,
    pub listen: u16,
    pub target: String,
    pub port: u16,
}

impl Tunnel {
    pub fn spec(&self) -> Result<(&'static str, String)> {
        ensure!(self.listen > 0, "Invalid listening port");
        let bind = format!("127.0.0.1:{}", self.listen);
        if self.direction == Direction::Dynamic {
            return Ok(("-D", bind));
        }
        ensure!(
            valid_host(&self.target) && self.port > 0,
            "Invalid tunnel destination"
        );
        let target = bracket(&self.target);
        Ok((
            if self.direction == Direction::Local {
                "-L"
            } else {
                "-R"
            },
            format!("{bind}:{target}:{}", self.port),
        ))
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Host {
    pub id: Uuid,
    pub revision: Uuid,
    pub name: String,
    pub address: String,
    pub port: u16,
    pub user: String,
    pub auth: Auth,
    pub key: String,
    pub certificate: String,
    pub group: String,
    pub tags: String,
    pub via: String,
    pub directory: String,
    pub production: bool,
    pub favorite: bool,
    pub bookmarks: Vec<PathBuf>,
    pub tunnel: Option<Tunnel>,
    pub last_used: u64,
    pub remember: bool,
}
impl Default for Host {
    fn default() -> Self {
        Self {
            id: Uuid::new_v4(),
            revision: Uuid::new_v4(),
            name: String::new(),
            address: String::new(),
            user: String::new(),
            port: 22,
            auth: Auth::Automatic,
            key: String::new(),
            certificate: String::new(),
            group: String::new(),
            tags: String::new(),
            via: String::new(),
            directory: String::new(),
            production: false,
            favorite: false,
            bookmarks: Vec::new(),
            tunnel: None,
            last_used: 0,
            remember: false,
        }
    }
}

#[derive(Clone, Serialize, Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub struct Catalog {
    pub groups: BTreeSet<String>,
    pub hosts: Vec<Host>,
    pub local_bookmarks: Vec<PathBuf>,
    pub routes: BTreeMap<String, String>,
    pub layouts: BTreeMap<String, Vec<Uuid>>,
    pub snippets: BTreeMap<String, String>,
}

impl Catalog {
    pub fn group_names(&self) -> BTreeSet<String> {
        self.groups
            .iter()
            .chain(self.routes.keys())
            .chain(self.hosts.iter().map(|host| &host.group))
            .filter(|name| !name.is_empty())
            .cloned()
            .collect()
    }

    pub fn edit_group(&mut self, previous: Option<&str>, name: &str, route: &str) -> Result<()> {
        ensure!(
            valid_label(name, 100)
                && !name.trim().is_empty()
                && name.trim() == name
                && name != "默认组"
                && !name.eq_ignore_ascii_case("Default group"),
            "Choose a valid group name"
        );
        validate_route(route)?;
        let groups = self.group_names();
        ensure!(
            previous.is_none_or(|old| groups.contains(old)),
            "Group no longer exists"
        );
        ensure!(
            !groups
                .iter()
                .any(|g| Some(g.as_str()) != previous && g.to_lowercase() == name.to_lowercase()),
            "This group already exists"
        );
        if let Some(old) = previous {
            self.groups.remove(old);
            let previous_route = self.routes.remove(old).unwrap_or_default();
            for host in self.hosts.iter_mut().filter(|h| h.group == old) {
                host.group = name.into();
                if previous_route != route && host.via.is_empty() {
                    host.revision = Uuid::new_v4();
                    host.remember = false;
                }
            }
        }
        self.groups.insert(name.into());
        if !route.is_empty() {
            self.routes.insert(name.into(), route.into());
        }
        Ok(())
    }

    pub fn remove_group(&mut self, name: &str) {
        if name.is_empty() {
            return;
        }
        self.groups.remove(name);
        let route = self.routes.remove(name).unwrap_or_default();
        for host in self.hosts.iter_mut().filter(|h| h.group == name) {
            // Removing a folder must never silently change the hop used to reach its members.
            if host.via.is_empty() {
                host.via = route.clone()
            }
            host.group.clear();
        }
    }

    pub fn validate(&self) -> Result<()> {
        let mut seen = HashSet::new();
        ensure!(
            self.hosts.len() <= 2048
                && self.routes.len() <= 2048
                && self.groups.len() <= 2048
                && self
                    .groups
                    .iter()
                    .all(|g| valid_label(g, 100) && !g.trim().is_empty())
                && self.layouts.len() <= 256
                && self.snippets.len() <= 256,
            "Too many server records"
        );
        for (group, route) in &self.routes {
            ensure!(
                valid_label(group, 100) && !group.is_empty(),
                "Invalid group"
            );
            validate_route(route)?;
        }
        for h in &self.hosts {
            ensure!(seen.insert(h.id), "Duplicate server");
            self.resolved(h).validate()?;
        }
        for (label, ids) in &self.layouts {
            ensure!(
                valid_label(label, 100)
                    && !ids.is_empty()
                    && ids.len() <= 12
                    && ids.iter().all(|id| seen.contains(id)),
                "Invalid terminal layout"
            );
        }
        for (label, body) in &self.snippets {
            ensure!(
                valid_label(label, 100) && valid_label(body, 2048),
                "Invalid command snippet"
            );
        }
        Ok(())
    }
    pub fn resolved(&self, host: &Host) -> Host {
        let mut h = host.clone();
        if h.via.is_empty()
            && let Some(via) = self.routes.get(&h.group)
        {
            h.via = via.clone();
        }
        h
    }
    pub fn remove(&mut self, id: Uuid) {
        self.hosts.retain(|h| h.id != id);
        self.layouts.retain(|_, ids| {
            ids.retain(|x| *x != id);
            !ids.is_empty()
        });
    }
}

pub fn valid_label(value: &str, max: usize) -> bool {
    value.len()<=max&&!value.chars().any(|c| c.is_control() || matches!(c,'\u{202a}'..='\u{202e}'|'\u{2066}'..='\u{2069}'|'\u{200b}'..='\u{200f}'|'\u{feff}'))
}
pub fn valid_host(value: &str) -> bool {
    if value.parse::<Ipv6Addr>().is_ok() {
        return true;
    }
    !value.is_empty()
        && value.len() <= 253
        && value.split('.').all(|part| {
            !part.is_empty()
                && part.len() <= 63
                && !part.starts_with('-')
                && !part.ends_with('-')
                && part
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
        })
}
fn valid_user(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && !name.starts_with('-')
        && name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'-'))
}
fn bracket(host: &str) -> String {
    if host.contains(':') {
        format!("[{host}]")
    } else {
        host.to_string()
    }
}
pub fn parse_port(s: &str) -> Result<u16> {
    s.parse().ok().filter(|p| *p > 0).context("Invalid port")
}
fn address(raw: &str) -> Result<(&str, Option<u16>)> {
    let (host, port) = if let Some(rest) = raw.strip_prefix('[') {
        let (ip, suffix) = rest.split_once(']').context("Invalid IPv6 address")?;
        ensure!(ip.parse::<Ipv6Addr>().is_ok(), "Invalid IPv6 address");
        (
            ip,
            if suffix.is_empty() {
                None
            } else {
                Some(parse_port(
                    suffix.strip_prefix(':').context("Invalid port")?,
                )?)
            },
        )
    } else if raw.parse::<Ipv6Addr>().is_ok() {
        (raw, None)
    } else if let Some((host, p)) = raw.split_once(':') {
        (host, Some(parse_port(p)?))
    } else {
        (raw, None)
    };
    ensure!(valid_host(host), "Invalid server address");
    Ok((host, port))
}
fn validate_route(route: &str) -> Result<()> {
    if route.is_empty() {
        return Ok(());
    }
    if let Some(value) = route
        .strip_prefix("http://")
        .or_else(|| route.strip_prefix("socks5://"))
    {
        let (host, port) = address(value)?;
        ensure!(
            port.is_some() && !host.contains(':'),
            "Proxy requires a hostname and port"
        );
        return Ok(());
    }
    let mut seen = HashSet::new();
    for hop in route.split(',') {
        let raw = if let Some((user, raw)) = hop.split_once('@') {
            ensure!(valid_user(user), "Invalid jump host user");
            raw
        } else {
            hop
        };
        let (host, port) = address(raw)?;
        ensure!(
            seen.len() < 6 && seen.insert((host.to_ascii_lowercase(), port.unwrap_or(22))),
            "Invalid or repeated jump host"
        );
    }
    Ok(())
}

fn key_path(path: &str) -> Result<PathBuf> {
    ensure!(
        valid_label(path, 4096) && !path.contains(['%', '$', '"']),
        "Select an absolute key file path"
    );
    let path = if let Some(rel) = path.strip_prefix("~/") {
        dirs::home_dir()
            .context("Home folder unavailable")?
            .join(rel)
    } else {
        PathBuf::from(path)
    };
    ensure!(path.is_absolute(), "Select an absolute key file path");
    Ok(path)
}

impl Host {
    pub fn title(&self) -> &str {
        if self.name.is_empty() {
            &self.address
        } else {
            &self.name
        }
    }
    pub fn target(&self) -> String {
        let user = if self.user.is_empty() {
            String::new()
        } else {
            format!("{}@", self.user)
        };
        let port = if self.auth == Auth::Alias {
            String::new()
        } else {
            format!(":{}", self.port)
        };
        format!("{user}{}{port}", bracket(&self.address))
    }
    pub fn validate(&self) -> Result<()> {
        ensure!(valid_host(&self.address), "Invalid server address");
        ensure!(self.port > 0, "Invalid port");
        ensure!(
            valid_user(&self.user) || (self.user.is_empty() && self.auth == Auth::Alias),
            "Enter a valid SSH user"
        );
        ensure!(
            valid_label(&self.name, 120)
                && valid_label(&self.tags, 300)
                && valid_label(&self.group, 100)
                && self.bookmarks.len() <= 256,
            "Invalid server details"
        );
        ensure!(
            valid_label(&self.directory, 4096)
                && (self.directory.is_empty() || self.directory.starts_with('/')),
            "Enter an absolute remote folder"
        );
        if matches!(self.auth, Auth::Key | Auth::Certificate) {
            key_path(&self.key)?;
        }
        if self.auth == Auth::Certificate {
            key_path(&self.certificate)?;
        }
        if self.auth == Auth::Alias {
            ensure!(self.via.is_empty(), "Configure alias routing in OpenSSH");
        }
        validate_route(&self.via)?;
        if let Some(tunnel) = &self.tunnel {
            tunnel.spec()?;
        }
        ensure!(
            !self.remember || self.may_store_password(),
            "Only direct password authentication can use the keychain"
        );
        Ok(())
    }
    pub fn may_store_password(&self) -> bool {
        matches!(self.auth, Auth::Automatic | Auth::Password) && self.via.is_empty()
    }
    pub fn session_id(&self) -> String {
        let mut hash = Sha256::new();
        for value in [
            &self.address,
            &self.user,
            &self.via,
            &self.key,
            &self.certificate,
        ] {
            hash.update(value.as_bytes());
            hash.update([0]);
        }
        hash.update(self.port.to_be_bytes());
        hash.update([self.auth as u8, self.production as u8]);
        hash.update(self.revision.as_bytes());
        format!("{}-{}", self.id.simple(), hex::encode(hash.finalize()))
    }
    pub fn credential_key(&self) -> String {
        format!("luma-servers/ssh/{}", self.session_id())
    }
    pub fn parse(input: &str) -> Result<Self> {
        ensure!(valid_label(input, 4096), "Invalid SSH address");
        let mut tokens = shlex::split(input)
            .context("Invalid SSH address")?
            .into_iter()
            .peekable();
        if tokens.peek().is_some_and(|token| token == "ssh") {
            tokens.next();
        }
        let mut host = Self::default();
        let mut destination = None;
        let mut port = None;
        while let Some(arg) = tokens.next() {
            ensure!(destination.is_none(), "Remote commands cannot be imported");
            match arg.as_str() {
                "-p" if port.is_none() => {
                    port = Some(parse_port(&tokens.next().context("Invalid port")?)?)
                }
                "-l" if host.user.is_empty() => {
                    host.user = tokens.next().context("Missing SSH user")?
                }
                "-J" if host.via.is_empty() => {
                    host.via = tokens.next().context("Missing jump host")?
                }
                "-i" if host.key.is_empty() => {
                    host.key = tokens.next().context("Missing key path")?;
                    host.auth = Auth::Key;
                }
                _ if arg.starts_with('-') => bail!("Unsupported SSH option"),
                _ => destination = Some(arg),
            }
        }
        let value = destination.context("Enter a server address")?;
        let raw = value.strip_prefix("ssh://").unwrap_or(&value);
        let addr = if let Some((user, addr)) = raw.split_once('@') {
            ensure!(host.user.is_empty() && valid_user(user), "Invalid SSH user");
            host.user = user.to_owned();
            addr
        } else {
            raw
        };
        let (name, explicit) = address(addr)?;
        ensure!(port.is_none() || explicit.is_none(), "Port specified twice");
        host.address = name.into();
        host.port = port.or(explicit).unwrap_or(22);
        if host.user.is_empty() {
            host.user = whoami_fallback();
        }
        host.validate()?;
        Ok(host)
    }
    pub fn base_args(&self, known_hosts: &Path, config: Option<&Path>) -> Result<Vec<String>> {
        self.validate()?;
        let mut args = Vec::new();
        if self.auth != Auth::Alias {
            args.extend([
                "-F".into(),
                match config {
                    Some(p) => p.to_str().context("Invalid SSH config path")?.into(),
                    None => "none".into(),
                },
            ]);
        }
        for opt in [
            "StrictHostKeyChecking=ask",
            "UpdateHostKeys=no",
            "ForwardAgent=no",
            "ForwardX11=no",
            "PermitLocalCommand=no",
            "ControlMaster=no",
            "ControlPath=none",
            "ConnectTimeout=15",
            "ServerAliveInterval=20",
            "ServerAliveCountMax=3",
            "NumberOfPasswordPrompts=2",
            "RemoteCommand=none",
            "EscapeChar=none",
        ] {
            args.push(format!("-o{opt}"))
        }
        if self.auth != Auth::Alias {
            args.push(format!(
                "-oUserKnownHostsFile={}",
                quoted_path(known_hosts)?
            ));
            args.extend(["-p".into(), self.port.to_string()]);
        }
        if !self.user.is_empty() {
            args.extend(["-l".into(), self.user.clone()]);
        }
        match self.auth {
            Auth::Automatic | Auth::Alias => {}
            Auth::Agent => args.extend([
                "-oIdentityFile=none".into(),
                "-oPreferredAuthentications=publickey".into(),
            ]),
            Auth::Password => args.extend([
                "-oPreferredAuthentications=password".into(),
                "-oPubkeyAuthentication=no".into(),
                "-oKbdInteractiveAuthentication=no".into(),
            ]),
            Auth::Key | Auth::Certificate => {
                args.extend([
                    "-oIdentitiesOnly=yes".into(),
                    "-i".into(),
                    key_path(&self.key)?.to_string_lossy().into_owned(),
                ]);
                if self.auth == Auth::Certificate {
                    args.push(format!(
                        "-oCertificateFile={}",
                        quoted_path(&key_path(&self.certificate)?)?
                    ));
                }
            }
        }
        if let Some(proxy) = self
            .via
            .strip_prefix("socks5://")
            .or_else(|| self.via.strip_prefix("http://"))
        {
            let mode = if self.via.starts_with("http") {
                "connect"
            } else {
                "5"
            };
            let program = ["/usr/bin/nc", "/bin/nc"]
                .into_iter()
                .find(|p| Path::new(p).is_file())
                .context("This proxy needs OpenBSD netcat")?;
            args.push(format!(
                "-oProxyCommand={program} -X {mode} -x {proxy} %h %p"
            ));
        } else if !self.via.is_empty() {
            ensure!(config.is_some(), "Jump host configuration required");
            args.extend(["-J".into(), self.via.clone()]);
        }
        Ok(args)
    }
}
fn whoami_fallback() -> String {
    std::env::var(if cfg!(windows) { "USERNAME" } else { "USER" }).unwrap_or_default()
}
pub fn quoted_path(path: &Path) -> Result<String> {
    let text = path.to_str().context("Invalid SSH path")?;
    ensure!(
        path.is_absolute() && valid_label(text, 4096) && !text.contains(['"', '$']),
        "Invalid SSH path"
    );
    Ok(format!(
        "\"{}\"",
        text.replace('\\', "/").replace('%', "%%")
    ))
}
pub fn ssh_program() -> Result<PathBuf> {
    #[cfg(windows)]
    let binary = std::env::var_os("SystemRoot")
        .map(PathBuf::from)
        .context("Missing Windows system directory")?
        .join("System32/OpenSSH/ssh.exe");
    #[cfg(not(windows))]
    let binary = PathBuf::from("/usr/bin/ssh");
    ensure!(binary.is_file(), "Install the OpenSSH client first");
    Ok(binary)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn password_preference_is_available_for_direct_auto_and_password_only() -> Result<()> {
        let mut host = Host::parse("ops@dev.example")?;
        host.remember = true;
        for auth in [Auth::Automatic, Auth::Password] {
            host.auth = auth;
            host.validate()?;
            let stored: Host = serde_json::from_str(&serde_json::to_string(&host)?)?;
            assert!(stored.remember);
            assert_eq!(host.credential_key(), stored.credential_key());
            host.via = "jump.example".into();
            assert!(host.validate().is_err());
            host.via.clear();
        }
        for auth in [Auth::Alias, Auth::Agent, Auth::Certificate, Auth::Key] {
            host.auth = auth;
            assert!(!host.may_store_password());
        }
        Ok(())
    }

    #[test]
    fn groups_can_precede_hosts_and_preserve_their_routes_when_removed() {
        let mut catalog = Catalog::default();
        catalog
            .edit_group(None, "Staging", "gateway")
            .expect("new group");
        assert!(catalog.hosts.is_empty());
        assert!(catalog.edit_group(None, "staging", "").is_err());
        assert!(catalog.edit_group(None, "", "").is_err());
        let raw = serde_json::to_string(&catalog).expect("save empty group");
        let mut catalog: Catalog = serde_json::from_str(&raw).expect("load group");
        assert!(catalog.group_names().contains("Staging"));
        let mut host = Host::parse("ops@web").expect("new host");
        assert!(host.group.is_empty());
        host.group = "Staging".into();
        let id = catalog.resolved(&host).session_id();
        catalog.hosts.push(host);
        catalog
            .edit_group(Some("Staging"), "QA", "gateway")
            .expect("rename");
        assert_eq!(catalog.hosts.first().expect("member").group, "QA");
        catalog.remove_group("QA");
        let member = catalog.hosts.first().expect("unassigned");
        assert!(member.group.is_empty());
        assert_eq!(member.via, "gateway");
        assert_eq!(member.session_id(), id);
        assert!(catalog.group_names().is_empty());
    }
    #[test]
    fn ssh_import_and_route_are_structured() {
        let h = Host::parse("ssh -p 2200 -J ops@bastion:2201,edge -i '/demo/id test' user@[::1]")
            .expect("safe connection");
        assert_eq!(h.address, "::1");
        assert_eq!(h.port, 2200);
        assert_eq!(h.user, "user");
        for s in [
            "ssh -p notaport host",
            "ssh -l me user@host",
            "ssh -o ProxyCommand=x target",
            "-F secret",
            "ssh a@host run",
            "foo:bar@host",
            "a@b:22:00",
            "-J user@x;program user@target",
            "ssh user@foo\nnext",
        ] {
            assert!(Host::parse(s).is_err(), "{s}")
        }
    }
    #[test]
    fn ssh_connection_identity_and_tunnel() {
        let h = Host::parse("ops@host").expect("host");
        let mut changed = h.clone();
        changed.via = "ops@gateway".into();
        assert_ne!(h.session_id(), changed.session_id());
        let tunnel = Tunnel {
            direction: Direction::Local,
            listen: 7001,
            target: "db".into(),
            port: 5432,
        };
        assert_eq!(tunnel.spec().expect("valid").1, "127.0.0.1:7001:db:5432");
        let mut hostile = h.clone();
        hostile.via = "http://proxy:3128;ls".into();
        assert!(hostile.validate().is_err());
        let args = h
            .base_args(&std::env::temp_dir().join("known_hosts"), None)
            .expect("args");
        assert!(args.iter().any(|s| s == "-oStrictHostKeyChecking=ask"));
        assert!(args.iter().any(|s| s == "-oControlPath=none"));
    }
}
