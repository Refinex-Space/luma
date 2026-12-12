use crate::ProxySettings;
use collections::HashMap;
use gpui::{App, Global};
use proxy_handshake::ProxySpec;
use url::Url;

#[derive(Default)]
pub struct LocalProxy {
    pub http: Option<Url>,
    pub https: Option<Url>,
}

impl Global for LocalProxy {}

fn parse_proxy(value: &str) -> Option<Url> {
    let url = Url::parse(value.trim()).ok()?;
    ProxySpec::parse(&url).ok()?;
    Some(url)
}

impl ProxySettings {
    pub fn resolve_proxy(&self, system: impl FnOnce() -> LocalProxy) -> LocalProxy {
        if let Some(value) = self
            .proxy
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            let url = parse_proxy(value);
            if url.is_none() {
                log::warn!("Invalid proxy setting");
            }
            return LocalProxy {
                http: url.clone(),
                https: url,
            };
        }
        LocalProxy::from_environment(|name| std::env::var(name).ok()).unwrap_or_else(system)
    }
}

impl LocalProxy {
    fn from_environment(get: impl Fn(&str) -> Option<String>) -> Option<Self> {
        let read = |name: &str| {
            [name, &name.to_ascii_lowercase()]
                .into_iter()
                .find_map(|key| get(key).and_then(|value| parse_proxy(&value)))
        };
        let all = read("ALL_PROXY");
        let http = if get("REQUEST_METHOD").is_none() {
            read("HTTP_PROXY")
        } else {
            None
        };
        let https = read("HTTPS_PROXY");
        (all.is_some() || http.is_some() || https.is_some()).then(|| Self {
            http: http.or_else(|| all.clone()),
            https: https.or(all),
        })
    }

    pub async fn detect_system() -> Self {
        system_proxy().await.unwrap_or_default()
    }

    pub fn apply_to_env(is_local: bool, env: &mut HashMap<String, String>, cx: &App) {
        if is_local && let Some(proxy) = cx.try_global::<Self>() {
            proxy.extend_env(env, http_client::read_no_proxy_from_env());
        }
    }

    fn extend_env(&self, env: &mut HashMap<String, String>, no_proxy: Option<String>) {
        if self.http.is_none() && self.https.is_none() {
            return;
        }
        if !env.contains_key("ALL_PROXY") && !env.contains_key("all_proxy") {
            for (name, url) in [("HTTP_PROXY", &self.http), ("HTTPS_PROXY", &self.https)] {
                let lower = name.to_ascii_lowercase();
                if let Some(url) = url
                    && !env.contains_key(name)
                    && !env.contains_key(&lower)
                {
                    env.insert(name.to_owned(), url.to_string());
                    env.insert(lower, url.to_string());
                }
            }
        }
        let mut exclusions = env
            .get("NO_PROXY")
            .or_else(|| env.get("no_proxy"))
            .cloned()
            .or(no_proxy)
            .unwrap_or_default();
        for host in ["localhost", "127.0.0.1", "::1", "127.0.0.0/8"] {
            if !exclusions.split(',').any(|entry| entry.trim() == host) {
                if !exclusions.is_empty() {
                    exclusions.push(',');
                }
                exclusions.push_str(host);
            }
        }
        env.insert("NO_PROXY".into(), exclusions.clone());
        env.insert("no_proxy".into(), exclusions);
    }

    fn from_static(http: Option<Url>, https: Option<Url>, socks: Option<Url>) -> Self {
        Self {
            http: http.or_else(|| socks.clone()),
            https: https.or(socks),
        }
    }
}

#[cfg(target_os = "macos")]
async fn system_proxy() -> Option<LocalProxy> {
    use system_configuration::{
        core_foundation::{number::CFNumber, string::CFString},
        dynamic_store::SCDynamicStoreBuilder,
    };
    let settings = SCDynamicStoreBuilder::new("Luma").build()?.get_proxies()?;
    let number = |key: &str| {
        settings
            .find(CFString::new(key))?
            .downcast::<CFNumber>()?
            .to_i32()
    };
    let read = |key: &str, scheme: &str| {
        if number(&format!("{key}Enable"))? != 1 {
            return None;
        }
        let host = settings
            .find(CFString::new(&format!("{key}Proxy")))?
            .downcast::<CFString>()?;
        let port = number(&format!("{key}Port"))?;
        parse_proxy(&format!("{scheme}://{host}:{port}"))
    };
    Some(LocalProxy::from_static(
        read("HTTP", "http"),
        read("HTTPS", "http"),
        read("SOCKS", "socks5h"),
    ))
}

#[cfg(target_os = "windows")]
async fn system_proxy() -> Option<LocalProxy> {
    let settings = windows_registry::CURRENT_USER
        .open(r"Software\Microsoft\Windows\CurrentVersion\Internet Settings")
        .ok()?;
    if settings.get_u32("ProxyEnable").ok()? != 1 {
        return None;
    }
    Some(windows_proxy(&settings.get_string("ProxyServer").ok()?))
}

#[cfg(any(target_os = "windows", test))]
fn windows_proxy(server: &str) -> LocalProxy {
    let read = |key: &str, scheme: &str| {
        let address = if server.contains('=') {
            server
                .split(';')
                .filter_map(|entry| entry.split_once('='))
                .find(|(name, _)| name.trim().eq_ignore_ascii_case(key))?
                .1
                .trim()
        } else if key == "socks" {
            return None;
        } else {
            server.trim()
        };
        if address.contains("://") {
            parse_proxy(address)
        } else {
            parse_proxy(&format!("{scheme}://{address}"))
        }
    };
    LocalProxy::from_static(
        read("http", "http"),
        read("https", "http"),
        read("socks", "socks5h"),
    )
}

#[cfg(target_os = "linux")]
async fn system_proxy() -> Option<LocalProxy> {
    let output = smol::process::Command::new("/usr/bin/gsettings")
        .args(["list-recursively", "org.gnome.system.proxy"])
        .kill_on_drop(true)
        .output()
        .await
        .ok()?;
    if !output.status.success() {
        return None;
    }
    gnome_proxy(std::str::from_utf8(&output.stdout).ok()?)
}

#[cfg(any(target_os = "linux", test))]
fn gnome_proxy(settings: &str) -> Option<LocalProxy> {
    let value = |key: &str| {
        settings
            .lines()
            .find_map(|line| {
                line.strip_prefix("org.gnome.system.proxy")?
                    .strip_prefix(key)
            })
            .map(|value| value.trim().trim_matches('\''))
    };
    if value(" mode ")? != "manual" {
        return None;
    }
    let read = |key: &str, scheme: &str| {
        let host = value(&format!(".{key} host "))?;
        let port = value(&format!(".{key} port "))?;
        parse_proxy(&format!("{scheme}://{host}:{port}"))
    };
    Some(LocalProxy::from_static(
        read("http", "http"),
        read("https", "http"),
        read("socks", "socks5h"),
    ))
}

#[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
async fn system_proxy() -> Option<LocalProxy> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proxy_detects_per_scheme_and_ignores_auto_scripts() {
        let proxy = windows_proxy("http=proxy.test:80;https=secure.test:8080");
        assert_eq!(
            proxy.http.as_ref().and_then(Url::host_str),
            Some("proxy.test")
        );
        assert_eq!(
            proxy.https.as_ref().and_then(Url::host_str),
            Some("secure.test")
        );
        assert!(gnome_proxy("org.gnome.system.proxy mode 'auto'").is_none());
        let gnome = gnome_proxy("org.gnome.system.proxy mode 'manual'\norg.gnome.system.proxy.https host 'proxy.test'\norg.gnome.system.proxy.https port 8080").expect("manual");
        assert_eq!(gnome.https.as_ref().and_then(Url::port), Some(8080));
        assert!(gnome.http.is_none());
    }

    #[test]
    fn proxy_prefers_manual_and_specific_environment() {
        let environment = LocalProxy::from_environment(|key| match key {
            "ALL_PROXY" => Some("socks5h://all.test:1080".into()),
            "https_proxy" => Some("http://secure.test".into()),
            _ => None,
        })
        .expect("environment proxy");
        assert_eq!(
            environment.http.as_ref().and_then(Url::host_str),
            Some("all.test")
        );
        assert_eq!(
            environment.https.as_ref().and_then(Url::host_str),
            Some("secure.test")
        );
        let manual = ProxySettings {
            proxy: Some(" http://manual.test:8080 ".into()),
        }
        .resolve_proxy(|| environment);
        assert_eq!(manual.http, manual.https);
        assert_eq!(
            manual.https.as_ref().and_then(Url::host_str),
            Some("manual.test")
        );
    }

    #[gpui::test]
    fn proxy_preserves_child_configuration_and_skips_remote(cx: &mut App) {
        cx.set_global(windows_proxy("proxy.test:8080"));
        let mut env = HashMap::from_iter([
            ("http_proxy".to_owned(), "http://explicit.test".to_owned()),
            ("NO_PROXY".to_owned(), "intranet.test".to_owned()),
        ]);
        let original = env.clone();
        LocalProxy::apply_to_env(false, &mut env, cx);
        assert_eq!(env, original);
        LocalProxy::apply_to_env(true, &mut env, cx);
        assert_eq!(env.get("http_proxy"), original.get("http_proxy"));
        assert!(!env.contains_key("HTTP_PROXY"));
        assert_eq!(
            env.get("HTTPS_PROXY").map(String::as_str),
            Some("http://proxy.test:8080/")
        );
        assert_eq!(env.get("HTTPS_PROXY"), env.get("https_proxy"));
        assert_eq!(env.get("NO_PROXY"), env.get("no_proxy"));
        assert_eq!(
            env.get("NO_PROXY").map(String::as_str),
            Some("intranet.test,localhost,127.0.0.1,::1,127.0.0.0/8")
        );
    }
}
