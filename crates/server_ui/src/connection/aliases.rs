use super::*;
use std::collections::BTreeMap;

#[derive(Clone, Default)]
pub(super) struct Alias {
    pub name: String,
    address: Option<String>,
    user: Option<String>,
    port: Option<u16>,
}

impl Alias {
    pub fn preview(&self) -> String {
        let mut fields = vec![self.name.clone()];
        if let Some(address) = &self.address {
            fields.push(address.clone());
        }
        if let Some(user) = &self.user {
            fields.push(user.clone());
        }
        if let Some(port) = self.port {
            fields.push(port.to_string());
        }
        fields.join(" · ")
    }
}

// The preview is intentionally literal. OpenSSH evaluates includes, wildcard blocks,
// Match expressions and substitutions only after a user approves an alias connection.
pub(super) fn preview(config: &str) -> Vec<Alias> {
    let mut aliases = BTreeMap::<String, Alias>::new();
    let mut names = Vec::new();
    for line in config.lines() {
        let mut parts = line
            .split('#')
            .next()
            .unwrap_or_default()
            .split([' ', '\t', '='])
            .filter(|part| !part.is_empty());
        let Some(directive) = parts.next() else {
            continue;
        };
        let directive = directive.to_ascii_lowercase();
        if matches!(directive.as_str(), "host" | "match") {
            names.clear();
            if directive == "host" {
                for name in parts.filter(|name| valid_host(name)) {
                    if aliases.len() >= 256 {
                        break;
                    }
                    let id = name.to_ascii_lowercase();
                    aliases.entry(id.clone()).or_insert_with(|| Alias {
                        name: name.to_owned(),
                        ..Default::default()
                    });
                    names.push(id);
                }
            }
            continue;
        }
        if !matches!(directive.as_str(), "user" | "hostname" | "port") {
            continue;
        }
        let Some(value) = parts.next() else { continue };
        if parts.next().is_some() {
            continue;
        }
        for name in &names {
            let Some(alias) = aliases.get_mut(name) else {
                continue;
            };
            match directive.as_str() {
                "hostname" if alias.address.is_none() && valid_host(value) => {
                    alias.address = Some(value.into())
                }
                "user"
                    if alias.user.is_none()
                        && value.len() <= 128
                        && !value.starts_with('-')
                        && value
                            .bytes()
                            .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte)) =>
                {
                    alias.user = Some(value.into())
                }
                "port" if alias.port.is_none() => alias.port = parse_port(value).ok(),
                _ => {}
            }
        }
    }
    aliases.into_values().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_includes_only_literal_hosts_and_safe_fields() {
        let aliases = preview(
            "Host example EXAMPLE *.internal !ignored\nHostName=app.invalid\nUser deploy\nPort 2222\nProxyCommand command\nMatch exec xyz\nHostName other.invalid\nHost *\nPort 22\nHost batch\nHostName %h.example\nUser unsafe!\n",
        );
        let labels = aliases.iter().map(Alias::preview).collect::<Vec<_>>();
        assert_eq!(labels, ["batch", "example · app.invalid · deploy · 2222"]);
    }
}
