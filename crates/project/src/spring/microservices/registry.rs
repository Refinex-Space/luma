use super::*;
use futures::{AsyncReadExt as _, AsyncWriteExt as _};
use gpui::FutureExt as _;
use serde::Deserialize;
use std::{
    net::{Ipv4Addr, SocketAddrV4},
    time::{Duration, Instant},
};
use zeroize::Zeroizing;

const LIMIT: usize = 512 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Provider {
    Consul,
    Nacos,
}

#[derive(Clone, Debug)]
pub struct Observation {
    pub provider: Provider,
    pub service: String,
    pub port: u16,
    pub instances: usize,
    pub healthy: usize,
    captured: Instant,
}

impl Observation {
    pub fn expired(&self) -> bool {
        self.captured.elapsed() >= Duration::from_secs(60)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn synthetic(
        provider: Provider,
        service: String,
        port: u16,
        instances: usize,
        healthy: usize,
        expired: bool,
    ) -> Self {
        Self {
            provider,
            service,
            port,
            instances,
            healthy,
            captured: Instant::now() - Duration::from_secs(if expired { 61 } else { 0 }),
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct ConsulNode {
    service: ConsulService,
    checks: Vec<Check>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct ConsulService {
    service: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Check {
    status: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Instances {
    name: String,
    group_name: Option<String>,
    #[serde(default)]
    reach_protection_threshold: bool,
    hosts: Vec<Host>,
}

#[derive(Deserialize)]
struct Host {
    healthy: bool,
    enabled: bool,
}

impl Provider {
    fn path(self, service: &str) -> Option<String> {
        if !service_name(service) {
            return None;
        }
        Some(match self {
            Self::Consul => format!("/v1/health/service/{service}"),
            Self::Nacos => format!(
                "/nacos/v1/ns/instance/list?serviceName={service}&groupName=DEFAULT_GROUP&healthyOnly=false"
            ),
        })
    }

    fn counts(self, service: &str, body: &[u8]) -> Option<(usize, usize)> {
        // Serde skips metadata, addresses, tags and tokens. Preserve no instance identifiers.
        match self {
            Self::Consul => {
                let nodes: Vec<ConsulNode> = serde_json::from_slice(body).ok()?;
                if nodes.len() > 4096
                    || nodes.iter().any(|node| {
                        node.service.service != service
                            || node.checks.iter().any(|check| {
                                !matches!(
                                    check.status.as_str(),
                                    "passing" | "warning" | "critical" | "maintenance"
                                )
                            })
                    })
                {
                    return None;
                }
                let healthy = nodes
                    .iter()
                    .filter(|node| {
                        !node.checks.is_empty()
                            && node.checks.iter().all(|check| check.status == "passing")
                    })
                    .count();
                Some((nodes.len(), healthy))
            }
            Self::Nacos => {
                let instances: Instances = serde_json::from_slice(body).ok()?;
                if instances.hosts.len() > 4096
                    || instances.reach_protection_threshold
                    || instances
                        .group_name
                        .as_deref()
                        .is_some_and(|name| name != "DEFAULT_GROUP")
                    || !(instances.name == service
                        || instances.name.strip_prefix("DEFAULT_GROUP@@") == Some(service))
                {
                    return None;
                }
                let healthy = instances
                    .hosts
                    .iter()
                    .filter(|host| host.enabled && host.healthy)
                    .count();
                Some((instances.hosts.len(), healthy))
            }
        }
    }
}

fn invalid() -> &'static str {
    i18n::t("The local registry returned an incomplete or unexpected response.")
}

fn parse(provider: Provider, service: &str, response: &[u8]) -> Result<(usize, usize)> {
    ensure!(response.len() <= LIMIT, "{}", invalid());
    let mut headers = [httparse::EMPTY_HEADER; 64];
    let mut message = httparse::Response::new(&mut headers);
    let httparse::Status::Complete(offset) = message.parse(response).ok().context(invalid())?
    else {
        anyhow::bail!("{}", invalid())
    };
    match message.code {
        Some(401 | 403) => anyhow::bail!(
            "{}",
            i18n::t("Registry access denied. Luma does not send credentials.")
        ),
        Some(200) => {}
        _ => anyhow::bail!("{}", invalid()),
    }
    ensure!(
        !message.headers.iter().any(|header| header
            .name
            .eq_ignore_ascii_case("X-Consul-Results-Filtered-By-ACLs")
            && !header.value.eq_ignore_ascii_case(b"false")),
        "{}",
        invalid()
    );
    let mut decoded = Zeroizing::new(Vec::new());
    let body = super::super::json_body(
        message.headers,
        response.get(offset..).context(invalid())?,
        &mut decoded,
        &["application/json"],
    )
    .context(invalid())?;
    provider.counts(service, body).context(invalid())
}

async fn query(
    provider: Provider,
    service: String,
    port: u16,
    lifetime: std::sync::Weak<()>,
) -> Result<Observation> {
    let path = provider.path(&service).context(invalid())?;
    ensure!(port != 0 && lifetime.strong_count() > 0, "{}", stale());
    let unavailable =
        i18n::t("Cannot read the selected local registry. Check the provider and port.");
    // This one-shot read has no proxy, DNS, automatic redirect, retry or cookie jar.
    let mut stream = smol::net::TcpStream::connect(SocketAddrV4::new(Ipv4Addr::LOCALHOST, port))
        .await
        .ok()
        .context(unavailable)?;
    ensure!(lifetime.strong_count() > 0, "{}", stale());
    let request = format!(
        "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAccept: application/json\r\nConnection: close\r\n\r\n"
    );
    stream
        .write_all(request.as_bytes())
        .await
        .ok()
        .context(unavailable)?;
    let mut response = Zeroizing::new(Vec::new());
    stream
        .take(LIMIT as u64 + 1)
        .read_to_end(&mut response)
        .await
        .ok()
        .context(unavailable)?;
    ensure!(lifetime.strong_count() > 0, "{}", stale());
    let (instances, healthy) = parse(provider, &service, &response)?;
    Ok(Observation {
        provider,
        service,
        port,
        instances,
        healthy,
        captured: Instant::now(),
    })
}

impl Project {
    /// Call only after a separate user confirmation of the provider, loopback port and service.
    pub fn observe_microservice(
        &mut self,
        index: Arc<Microservices>,
        row: usize,
        provider: Provider,
        port: u16,
        cx: &mut Context<Self>,
    ) -> Task<Result<Observation>> {
        cx.spawn(async move |project, cx| {
            let (service, lifetime) = project.update(cx, |p, cx| {
                p.check_microservices(&index, cx)?;
                let service = index
                    .rows
                    .get(row)
                    .and_then(Row::probe_service)
                    .context(stale())?;
                let slot = p.spring_project(index.tree).context(stale())?;
                anyhow::Ok((service.to_owned(), slot.configuration.lifetime()))
            })??;
            let executor = cx.background_executor().clone();
            let observation = cx
                .background_spawn(async move {
                    query(provider, service, port, lifetime)
                        .with_timeout(Duration::from_secs(4), &executor)
                        .await
                        .ok()
                        .context(i18n::t("The local registry request timed out."))?
                })
                .await?;
            project.update(cx, |p, cx| {
                p.check_microservices(&index, cx)?;
                Ok(observation)
            })?
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn responses_must_match_the_requested_service_and_scope() {
        let consul = Provider::Consul;
        let nacos = Provider::Nacos;
        for bad in [
            "",
            "..",
            "a..b",
            "a/b",
            "a?x",
            "a\r\n",
            "a#x",
            "https://localhost",
            "svc%2fadmin",
            "$",
        ] {
            assert!(nacos.path(bad).is_none() && consul.path(bad).is_none());
        }
        assert!(
            consul
                .counts("cart", br#"[{"Service":{"Service":"other"},"Checks":[]}]"#)
                .is_none()
        );
        assert!(
            nacos
                .counts("cart", br#"{"name":"OTHER@@cart","hosts":[]}"#)
                .is_none()
        );
        assert!(
            nacos
                .counts(
                    "cart",
                    br#"{"name":"cart","reachProtectionThreshold":true,"hosts":[]}"#
                )
                .is_none()
        );
        assert_eq!(
            nacos.counts(
                "cart",
                br#"{"name":"cart","hosts":[{"enabled":false,"healthy":true}]}"#
            ),
            Some((1, 0))
        );
        assert!(
            parse(
                consul,
                "cart",
                b"HTTP/1.1 302 Found\r\nLocation: /private\r\n\r\n"
            )
            .is_err()
        );
        assert!(parse(consul,"cart",b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nX-Consul-Results-Filtered-By-ACLs: true\r\n\r\n[]").is_err());
        assert!(
            parse(
                consul,
                "cart",
                b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 3\r\n\r\n[]"
            )
            .is_err()
        );
        assert_eq!(parse(consul,"cart",b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n2\r\n[]\r\n0\r\n\r\n").ok(),Some((0,0)));
        assert!(Observation::synthetic(consul, "cart".into(), 8500, 1, 1, true).expired());
    }

    #[test]
    fn loopback_observations_track_health_and_removal_without_following_redirects() -> Result<()> {
        smol::block_on(async {
            let lifetime = Arc::new(());
            for (provider, body, counts) in [
                (
                    Provider::Consul,
                    r#"[{"Service":{"Service":"inventory"},"Checks":[{"Status":"passing"}]},{"Service":{"Service":"inventory"},"Checks":[{"Status":"critical"}]}]"#,
                    (2, 1),
                ),
                (Provider::Consul, "[]", (0, 0)),
                (
                    Provider::Nacos,
                    r#"{"name":"DEFAULT_GROUP@@inventory","hosts":[{"healthy":true,"enabled":true}]}"#,
                    (1, 1),
                ),
                (
                    Provider::Nacos,
                    r#"{"name":"inventory","hosts":[]}"#,
                    (0, 0),
                ),
            ] {
                let listener = smol::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
                let port = listener.local_addr()?.port();
                let worker = async {
                    let (mut stream, address) = listener.accept().await?;
                    ensure!(address.ip().is_loopback(), "loopback");
                    let mut request = String::new();
                    let mut bytes = [0; 256];
                    while !request.ends_with("\r\n\r\n") {
                        let count = stream.read(&mut bytes).await?;
                        ensure!(count != 0 && request.len() < 1024, "invalid request");
                        request.push_str(std::str::from_utf8(&bytes[..count])?);
                    }
                    let path = provider.path("inventory").context("service")?;
                    assert_eq!(
                        request,
                        format!(
                            "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAccept: application/json\r\nConnection: close\r\n\r\n"
                        )
                    );
                    stream.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",body.len()).as_bytes()).await?;
                    anyhow::Ok(())
                };
                let ((), result) = futures::try_join!(
                    worker,
                    query(
                        provider,
                        "inventory".into(),
                        port,
                        Arc::downgrade(&lifetime)
                    )
                )?;
                assert_eq!((result.instances, result.healthy), counts);
            }
            Ok(())
        })
    }
}
