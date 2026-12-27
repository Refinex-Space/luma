use super::*;
use std::net::IpAddr;

fn canonical_address(address: &str) -> String {
    address
        .parse::<IpAddr>()
        .map(|ip| ip.to_string())
        .unwrap_or_else(|_| address.to_ascii_lowercase())
}

pub(crate) fn validate_jumps(host: &Host) -> Result<()> {
    if host.via.is_empty() || host.via.contains("://") {
        return Ok(());
    }
    let target = (canonical_address(&host.address), host.port);
    let mut hops = std::collections::HashSet::new();
    for hop in host.via.split(',') {
        let address = hop.split_once('@').map_or(hop, |(_, address)| address);
        let parsed = Host::parse(&format!("jump@{address}"))?;
        let key = (canonical_address(&parsed.address), parsed.port);
        ensure!(target != key, "A jump host cannot be the destination.");
        ensure!(hops.insert(key), "Invalid or repeated jump host");
    }
    Ok(())
}

pub(super) const DUPLICATE: &str =
    "This target already exists in this group. Use a different name or edit the existing server.";

pub(super) fn duplicate(host: &Host, catalog: &Catalog) -> bool {
    catalog.hosts.iter().any(|existing| {
        existing.id != host.id
            && existing.group == host.group
            && existing.user == host.user
            && existing.port == host.port
            && existing.name == host.name
            && (existing.auth == Auth::Alias) == (host.auth == Auth::Alias)
            && canonical_address(&existing.address) == canonical_address(&host.address)
    })
}

fn overlap(first: &Host, second: &Host) -> bool {
    let (Some(left), Some(right)) = (&first.tunnel, &second.tunnel) else {
        return false;
    };
    if left.listen != right.listen {
        return false;
    }
    match (left.direction, right.direction) {
        (Direction::Remote, Direction::Remote) => {
            canonical_address(&first.address) == canonical_address(&second.address)
        }
        (Direction::Remote, _) | (_, Direction::Remote) => false,
        _ => true,
    }
}

impl ServerPanel {
    pub(crate) fn forward_conflict(&self, host: &Host, cx: &App) -> bool {
        self.tunnels.keys().filter(|id| **id != host.id).any(|id| {
            self.host(*id, cx)
                .is_some_and(|other| overlap(host, &other))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn destination_must_not_occur_anywhere_in_the_chain() -> Result<()> {
        let mut host = Host::parse("ops@[::1]")?;
        host.via = "jump,ops@[0:0:0:0:0:0:0:1]:22".into();
        assert!(validate_jumps(&host).is_err());
        host.port = 2200;
        validate_jumps(&host)?;
        host.via = "ops@[::1],other@[0:0:0:0:0:0:0:1]".into();
        assert!(validate_jumps(&host).is_err());
        Ok(())
    }

    #[test]
    fn forwards_respect_local_and_remote_listening_namespaces() -> Result<()> {
        let mut first = Host::parse("ops@internal")?;
        first.tunnel = Some(Tunnel {
            direction: Direction::Local,
            listen: 9090,
            target: "db".into(),
            port: 5432,
        });
        let mut second = first.clone();
        second.address = "external".into();
        second.tunnel.as_mut().context("tunnel")?.direction = Direction::Dynamic;
        assert!(overlap(&first, &second));
        second.tunnel.as_mut().context("tunnel")?.direction = Direction::Remote;
        assert!(!overlap(&first, &second));
        first.tunnel.as_mut().context("tunnel")?.direction = Direction::Remote;
        assert!(!overlap(&first, &second));
        second.address = "INTERNAL".into();
        assert!(overlap(&first, &second));
        Ok(())
    }
}
