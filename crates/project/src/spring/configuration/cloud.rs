use super::{ConfigurationIndex, Definition, Location, Model, SourceRef, sensitive, uniform};
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Debug, Default)]
pub(in crate::spring) struct Cloud {
    pub(in crate::spring) application: Option<Name>,
    pub(in crate::spring) properties: BTreeMap<String, Name>,
    pub(in crate::spring) sources: Vec<Source>,
    pub(in crate::spring) routes: Vec<Route>,
    pub(in crate::spring) feign: Vec<FeignUrl>,
    pub(in crate::spring) uncertain: bool,
}

#[derive(Clone, Debug)]
pub(in crate::spring) struct Name {
    pub(in crate::spring) value: Option<String>,
    pub(in crate::spring) location: Location,
    pub(in crate::spring) uncertain: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Deserialize)]
pub(in crate::spring) enum Kind {
    Discovery,
    NacosDiscovery,
    NacosConfig,
    ConsulDiscovery,
    ConsulConfig,
    ConfigServer,
    Gateway,
    GatewayDiscovery,
}

#[derive(Clone, Debug)]
pub(in crate::spring) struct Source {
    pub(in crate::spring) kind: Kind,
    pub(in crate::spring) enabled: Option<bool>,
    pub(in crate::spring) register: Option<bool>,
    pub(in crate::spring) service: Option<Name>,
    pub(in crate::spring) location: Location,
    pub(in crate::spring) uncertain: bool,
}

#[derive(Clone, Debug)]
pub(in crate::spring) struct Route {
    pub(in crate::spring) id: Option<String>,
    pub(in crate::spring) service: Option<String>,
    pub(in crate::spring) external: bool,
    pub(in crate::spring) paths: Vec<String>,
    pub(in crate::spring) methods: Vec<String>,
    pub(in crate::spring) location: Location,
    pub(in crate::spring) uncertain: bool,
}

#[derive(Clone, Debug)]
pub(in crate::spring) struct FeignUrl {
    pub(in crate::spring) client: String,
    pub(in crate::spring) location: Location,
    pub(in crate::spring) uncertain: bool,
}

#[derive(Clone, Deserialize)]
#[serde(tag = "kind", deny_unknown_fields)]
pub(super) enum Value {
    Name {
        value: Option<String>,
        reference: Option<String>,
    },
    Imports {
        values: Vec<Kind>,
    },
    Switch {
        enabled: bool,
    },
    Path {
        values: Vec<String>,
    },
    Method {
        values: Vec<String>,
    },
    External,
}

#[derive(Clone)]
pub(super) struct Fact {
    key: String,
    value: Option<Value>,
    duplicate: bool,
}

const APPLICATION: &str = "spring.application.name";
const GATEWAY: &str = "spring.cloud.gateway.";
const IMPORT: &str = "spring.config.import";
const DISCOVERY: &str = "spring.cloud.discovery.enabled";
const REGISTER: &str = "spring.cloud.serviceregistry.autoregistration.enabled";
const NACOS_NAME: &str = "spring.cloud.nacos.discovery.service";
const CONSUL_NAME: &str = "spring.cloud.consul.discovery.servicename";
const CONFIG_NAME: &str = "spring.cloud.config.discovery.serviceid";

fn service_property(key: &str) -> bool {
    matches!(key, APPLICATION | NACOS_NAME | CONSUL_NAME | CONFIG_NAME)
        || (!key.starts_with("spring.")
            && !key.starts_with("feign.")
            && [".service", ".servicename", ".serviceid", ".service.name"]
                .iter()
                .any(|suffix| key.ends_with(suffix))
            && !sensitive(key))
}

fn provider(key: &str) -> Option<Kind> {
    match key {
        DISCOVERY | REGISTER => Some(Kind::Discovery),
        _ if key.starts_with("spring.cloud.nacos.discovery.") => Some(Kind::NacosDiscovery),
        _ if key.starts_with("spring.cloud.nacos.config.") => Some(Kind::NacosConfig),
        _ if key.starts_with("spring.cloud.consul.discovery.")
            || key.starts_with("spring.cloud.consul.serviceregistry.") =>
        {
            Some(Kind::ConsulDiscovery)
        }
        _ if key.starts_with("spring.cloud.consul.config.") => Some(Kind::ConsulConfig),
        _ if key.starts_with("spring.cloud.config.")
            && !key.starts_with("spring.cloud.config.server.") =>
        {
            Some(Kind::ConfigServer)
        }
        _ if key.starts_with(GATEWAY) && key.contains(".discovery.locator.") => {
            Some(Kind::GatewayDiscovery)
        }
        _ if key.starts_with(GATEWAY) => Some(Kind::Gateway),
        _ => None,
    }
}

fn is_import(key: &str) -> bool {
    key == IMPORT || key.starts_with("spring.config.import[")
}

fn feign_client(key: &str) -> Option<&str> {
    let (prefix, suffix) = key.rsplit_once('.')?;
    if !suffix.eq_ignore_ascii_case("url") {
        return None;
    }
    let (prefix, client) = if let Some(key) = prefix.strip_suffix(']') {
        let (prefix, client) = key.rsplit_once('[')?;
        // Spring map notation preserves dots and case in the actual context ID.
        if client.len() > 128 || !client.split('.').all(identifier) {
            return None;
        }
        (prefix, client)
    } else {
        let (prefix, client) = prefix.rsplit_once('.')?;
        if !identifier(client) {
            return None;
        }
        (prefix, client)
    };
    matches!(
        uniform(prefix).as_str(),
        "spring.cloud.openfeign.client.config" | "feign.client.config"
    )
    .then_some(client)
}

pub(in crate::spring) fn identifier(value: &str) -> bool {
    value.starts_with(|c: char| c.is_ascii_alphanumeric())
        && value.len() <= 96
        && value.bytes().any(|byte| byte.is_ascii_alphabetic())
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_-".contains(&byte))
        && safe_segment(value)
}

pub(in crate::spring) fn safe_segment(value: &str) -> bool {
    let lower = value.to_ascii_lowercase();
    !(sensitive(value)
        || lower.starts_with("sk-")
        || lower.starts_with("sk_")
        || [
            "ghp",
            "gho",
            "ghs",
            "githubpat",
            "akia",
            "asia",
            "xoxb",
            "xoxp",
        ]
        .iter()
        .any(|prefix| lower.starts_with(prefix))
        || value.len() >= 32 && value.bytes().all(|byte| byte.is_ascii_alphanumeric()))
}

fn allowed(key: &str, canonical: &str, value: &Value) -> bool {
    let field = route_field(canonical, key).map(|(_, field)| field);
    let predicate = field.is_some_and(|name| name.starts_with("predicates["));
    match value {
        Value::Name { value, reference } => {
            (service_property(canonical) || matches!(field, Some("id" | "uri")))
                && value.as_deref().is_none_or(identifier)
                && reference.as_ref().is_none_or(|key| {
                    super::valid_key(key) && service_property(&uniform(key)) && !sensitive(key)
                })
        }
        Value::Imports { values } => {
            is_import(canonical)
                && values.len() <= 3
                && values.iter().all(|kind| {
                    matches!(
                        kind,
                        Kind::NacosConfig | Kind::ConfigServer | Kind::ConsulConfig
                    )
                })
        }
        Value::Path { values } => {
            predicate
                && values.len() <= 32
                && values.iter().all(|path| {
                    path.starts_with('/')
                        && !path.contains("//")
                        && path.len() <= 256
                        && path
                            .bytes()
                            .all(|c| c.is_ascii_alphanumeric() || b"/_-{}*".contains(&c))
                        && path.split('/').all(safe_segment)
                })
        }
        Value::Method { values } => {
            predicate
                && values.len() <= 32
                && values.iter().all(|method| {
                    matches!(
                        method.as_str(),
                        "GET"
                            | "POST"
                            | "PUT"
                            | "PATCH"
                            | "DELETE"
                            | "HEAD"
                            | "OPTIONS"
                            | "TRACE"
                            | "CONNECT"
                    )
                })
        }
        Value::External => field == Some("uri") || feign_client(key).is_some(),
        Value::Switch { .. } => canonical.starts_with("spring.cloud."),
    }
}

pub(super) fn record(
    model: &mut Model,
    key: &str,
    definition: &Definition,
    value: Option<&Value>,
    duplicate: bool,
) -> bool {
    let canonical = uniform(key);
    let client = feign_client(key);
    if !service_property(&canonical)
        && provider(&canonical).is_none()
        && !canonical.starts_with("spring.config.")
        && !canonical.starts_with("spring.profiles.")
        && canonical != "spring.cloud.consul.enabled"
        && client.is_none()
    {
        return false;
    }
    let mut definition = definition.clone();
    definition.cloud = Some(Box::new(Fact {
        key: key.to_owned(),
        value: value
            .filter(|value| allowed(key, &canonical, value))
            .cloned(),
        duplicate,
    }));
    // Binder resolves imported documents at each declaration. Keep imports from
    // distinct documents separate even when both declare a list at index zero.
    let binding = if is_import(&canonical) {
        format!(
            "{}.{}.{}",
            definition.order, definition.source.document, canonical
        )
    } else if let Some(client) = client {
        // A Feign context ID is a map key, not a property name. Keep case and hyphens.
        let prefix = if canonical.starts_with("spring.") {
            "spring.cloud.openfeign"
        } else {
            "feign"
        };
        format!("{prefix}.client.config[{client}].url")
    } else if let Some((Slot::Map(family, id), field)) = route_field(&canonical, key) {
        format!("{GATEWAY}{family}routesmap[{id}].{field}")
    } else {
        canonical
    };
    model.property(&binding).definitions.push(definition);
    true
}

#[derive(Clone, Copy)]
struct Selection<'a> {
    fact: &'a Fact,
    location: &'a Location,
    empty: bool,
    ambiguous: bool,
    uncertain: bool,
}

type Selections<'a> = BTreeMap<&'a str, Selection<'a>>;

impl Selection<'_> {
    fn value(&self) -> Option<&Value> {
        self.fact.value.as_ref().filter(|_| !self.ambiguous)
    }

    fn name(&self, entries: &Selections<'_>, incomplete: bool) -> Name {
        let mut result = Name {
            value: None,
            location: self.location.clone(),
            uncertain: true,
        };
        let mut current = *self;
        // Cycles and nested fallbacks require the real Environment. A local
        // reference never authorizes expansion of an arbitrary configuration key.
        for _ in 0..8 {
            let Some(Value::Name { value, reference }) = current.value() else {
                return result;
            };
            if let Some(reference) = reference {
                let key = uniform(reference);
                if !service_property(&key) || sensitive(reference) {
                    return result;
                }
                if let Some(next) = entries.get(key.as_str()) {
                    current = *next;
                    continue;
                }
            }
            result.value = value.as_ref().filter(|value| identifier(value)).cloned();
            result.uncertain = incomplete
                || self.uncertain
                || current.uncertain
                || result.value.is_none()
                || reference.is_some();
            break;
        }
        result
    }
}

fn selected<'a>(model: &'a Model, profiles: &[String]) -> Selections<'a> {
    model
        .resolve(profiles, &[], &[], &[])
        .into_iter()
        .filter_map(|(key, choices)| {
            let first = choices.first()?;
            let SourceRef::File(definition) = first.source else {
                return None;
            };
            let fact = definition.cloud.as_deref()?;
            let location = definition.source.location.as_ref()?;
            // A file ID is traversal order, not a classpath tie breaker for
            // independent roots with a resource of the same name.
            let ambiguous = fact.duplicate
                || choices.iter().skip(1).any(|choice| {
                    let (layer, profile, priority, document, _) = first.priority;
                    let (other_layer, other_profile, other_priority, other_document, _) =
                        choice.priority;
                    (layer, profile, priority, document)
                        == (other_layer, other_profile, other_priority, other_document)
                        && (choice.value != first.value || choice.priority != first.priority)
                });
            Some((
                key,
                Selection {
                    fact,
                    location,
                    empty: definition.shape == "empty",
                    ambiguous,
                    uncertain: ambiguous
                        || definition.bootstrap()
                        || definition.shape == "placeholder",
                },
            ))
        })
        .collect()
}

fn gates(entries: &Selections<'_>, names: &[&str], uncertain: &mut bool) -> Option<bool> {
    let mut explicit = None;
    let mut gateway = None;
    let mut unknown = false;
    for name in names {
        let Some(entry) = entries.get(name) else {
            continue;
        };
        *uncertain |= entry.uncertain;
        if let Some(Value::Switch { enabled }) = entry.value() {
            // Version-specific Gateway prefixes are alternatives, not gates
            // that must all be enabled for a single server.
            if name.starts_with(GATEWAY)
                && gateway
                    .replace(*enabled)
                    .is_some_and(|previous| previous != *enabled)
            {
                *uncertain = true;
                return None;
            }
            explicit = Some(explicit.unwrap_or(true) && *enabled);
        } else {
            unknown = true;
            *uncertain = true;
        }
    }
    explicit.filter(|enabled| !*enabled || !unknown)
}

fn source(kind: Kind, entry: Selection<'_>, entries: &Selections<'_>, incomplete: bool) -> Source {
    let (enabled, register, service): (&[&str], &[&str], Option<&str>) = match kind {
        Kind::Discovery => (&[DISCOVERY], &[REGISTER], None),
        Kind::NacosDiscovery => (
            &[DISCOVERY, "spring.cloud.nacos.discovery.enabled"],
            &[REGISTER, "spring.cloud.nacos.discovery.registerenabled"],
            Some(NACOS_NAME),
        ),
        Kind::ConsulDiscovery => (
            &[
                DISCOVERY,
                "spring.cloud.consul.enabled",
                "spring.cloud.consul.discovery.enabled",
            ],
            &[
                REGISTER,
                "spring.cloud.consul.serviceregistry.enabled",
                "spring.cloud.consul.serviceregistry.autoregistration.enabled",
                "spring.cloud.consul.discovery.register",
            ],
            Some(CONSUL_NAME),
        ),
        Kind::NacosConfig => (&["spring.cloud.nacos.config.enabled"], &[], None),
        Kind::ConsulConfig => (
            &[
                "spring.cloud.consul.enabled",
                "spring.cloud.consul.config.enabled",
            ],
            &[],
            None,
        ),
        Kind::ConfigServer => (&["spring.cloud.config.enabled"], &[], Some(CONFIG_NAME)),
        Kind::Gateway => (
            &[
                "spring.cloud.gateway.enabled",
                "spring.cloud.gateway.mvc.enabled",
                "spring.cloud.gateway.server.webflux.enabled",
                "spring.cloud.gateway.server.webmvc.enabled",
            ],
            &[],
            None,
        ),
        Kind::GatewayDiscovery => (
            &[
                DISCOVERY,
                "spring.cloud.gateway.discovery.locator.enabled",
                "spring.cloud.gateway.server.webflux.discovery.locator.enabled",
            ],
            &[],
            None,
        ),
    };
    let service = service
        .and_then(|key| entries.get(key))
        .map(|item| item.name(entries, incomplete));
    let mut uncertain =
        incomplete || entry.uncertain || service.as_ref().is_some_and(|name| name.uncertain);
    Source {
        kind,
        enabled: gates(entries, enabled, &mut uncertain),
        register: gates(entries, register, &mut uncertain),
        service,
        location: entry.location.clone(),
        uncertain,
    }
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum Slot<'a> {
    Index(&'a str, usize),
    Map(&'a str, &'a str),
}

fn route_field<'a>(key: &'a str, original: &'a str) -> Option<(Slot<'a>, &'a str)> {
    let gateway = key.strip_prefix(GATEWAY)?;
    let family = ["server.webflux.", "server.webmvc.", "mvc.", ""]
        .into_iter()
        .find(|prefix| gateway.starts_with(prefix))?;
    let routes = gateway.strip_prefix(family)?;
    if let Some(route) = routes.strip_prefix("routes[") {
        let (index, field) = route.split_once("].")?;
        return Some((Slot::Index(family, index.parse().ok()?), field));
    }
    if !matches!(family, "mvc." | "server.webmvc.") {
        return None;
    }
    if let Some(route) = routes.strip_prefix("routesmap[") {
        let (id, field) = route.split_once("].")?;
        return Some((Slot::Map(family, id), field));
    }
    let (_, field) = routes.strip_prefix("routesmap.")?.split_once('.')?;
    let id = original
        .split('.')
        .nth(if family == "mvc." { 5 } else { 6 })?;
    Some((Slot::Map(family, id), field))
}

fn routes(entries: &Selections<'_>, incomplete: bool) -> Vec<Route> {
    let mut routes = BTreeMap::new();
    let mut variants = BTreeSet::new();
    for (key, entry) in entries {
        let Some((slot, field)) = route_field(key, &entry.fact.key) else {
            continue;
        };
        let id = match slot {
            Slot::Index(family, _) => {
                variants.insert(family);
                None
            }
            Slot::Map(family, id) => {
                variants.insert(family);
                identifier(id).then(|| id.to_owned())
            }
        };
        let route = routes.entry(slot).or_insert_with(|| Route {
            id,
            service: None,
            external: false,
            paths: Vec::new(),
            methods: Vec::new(),
            location: entry.location.clone(),
            uncertain: incomplete,
        });
        route.uncertain |= entry.uncertain;
        match field {
            "id" => {
                let name = entry.name(entries, incomplete);
                route.uncertain |= name.uncertain;
                route.id = name.value;
            }
            "uri" => {
                route.location = entry.location.clone();
                if matches!(entry.value(), Some(Value::External)) {
                    route.external = true;
                } else {
                    let name = entry.name(entries, incomplete);
                    route.uncertain |= name.uncertain;
                    route.service = name.value;
                }
            }
            _ if field.starts_with("predicates[") => match entry.value() {
                Some(Value::Path { values }) => route.paths.extend(values.iter().cloned()),
                Some(Value::Method { values }) => route.methods.extend(values.iter().cloned()),
                _ => {}
            },
            _ => {}
        }
    }
    let mut occurrences = BTreeMap::new();
    for id in routes.values().filter_map(|route| route.id.as_ref()) {
        *occurrences.entry(id.clone()).or_insert(0usize) += 1;
    }
    routes
        .into_values()
        .map(|mut route| {
            route.uncertain |= variants.len() > 1
                || route.service.is_none() && !route.external
                || route
                    .id
                    .as_ref()
                    .and_then(|id| occurrences.get(id))
                    .is_some_and(|count| *count > 1);
            route
        })
        .collect()
}

impl ConfigurationIndex {
    pub(in crate::spring) fn cloud(&self, module: &str, profiles: &[String]) -> Cloud {
        let Some(model) = self.cloud_models.get(module) else {
            return Cloud {
                uncertain: true,
                ..Default::default()
            };
        };
        let entries = selected(model, profiles);
        let uncertain = self.limited
            || model.incomplete
            || entries.iter().any(|(key, entry)| {
                let name = uniform(&entry.fact.key);
                is_import(&name)
                    || matches!(
                        name.as_str(),
                        "spring.config.location"
                            | "spring.config.additionallocation"
                            | "spring.config.name"
                    )
                    || key.starts_with("spring.profiles.") && entry.uncertain
            });
        let mut cloud = Cloud {
            application: entries
                .get(APPLICATION)
                .map(|entry| entry.name(&entries, uncertain)),
            routes: routes(&entries, uncertain),
            uncertain,
            ..Default::default()
        };
        let mut sources = BTreeMap::new();
        for (key, entry) in &entries {
            if service_property(key) && !sensitive(&entry.fact.key) {
                cloud
                    .properties
                    .insert(entry.fact.key.clone(), entry.name(&entries, uncertain));
            }
            if let Some(client) = feign_client(&entry.fact.key)
                && !entry.empty
            {
                cloud.feign.push(FeignUrl {
                    client: client.to_owned(),
                    location: entry.location.clone(),
                    uncertain: uncertain
                        || entry.uncertain
                        || key.starts_with("feign.")
                        || !matches!(entry.value(), Some(Value::External)),
                });
            }
            if let Some(kind) = provider(key) {
                sources.entry(kind).or_insert(*entry);
            }
            if let Some(Value::Imports { values }) = entry.value() {
                for kind in values {
                    if matches!(
                        kind,
                        Kind::NacosConfig | Kind::ConfigServer | Kind::ConsulConfig
                    ) {
                        sources.entry(*kind).or_insert(*entry);
                    }
                }
            }
        }
        cloud.sources = sources
            .into_iter()
            .map(|(kind, entry)| source(kind, entry, &entries, uncertain))
            .collect();
        cloud
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn read(model: Model, profiles: &[&str]) -> Cloud {
        let mut index = ConfigurationIndex::synthetic(0);
        let index = Arc::get_mut(&mut index).expect("Fresh test index");
        index.cloud_models.insert("edge".into(), model);
        index.cloud(
            "edge",
            &profiles
                .iter()
                .map(|name| name.to_string())
                .collect::<Vec<_>>(),
        )
    }

    fn name(value: &str) -> Value {
        Value::Name {
            value: Some(value.into()),
            reference: None,
        }
    }

    fn reference(key: &str) -> Value {
        Value::Name {
            value: Some("fallback".into()),
            reference: Some(key.into()),
        }
    }

    fn file(model: &mut Model, path: &str, rows: &[(&str, Option<Value>)]) {
        let order = model.keys.len();
        for (row, (key, value)) in rows.iter().enumerate() {
            let file_profile = path
                .split_once('-')
                .and_then(|(_, suffix)| suffix.split_once('.'))
                .map(|(profile, _)| profile.to_owned());
            let definition = Definition {
                source: super::super::Source {
                    name: path.into(),
                    path_label: path.into(),
                    document: 1,
                    profile: file_profile.clone(),
                    location: Some(Location {
                        path: path.into(),
                        range: Default::default(),
                    }),
                },
                file_profile,
                priority: if path.ends_with(".properties") { 3 } else { 2 },
                order,
                condition: None,
                control: None,
                shape: match value {
                    None
                    | Some(Value::Name {
                        reference: Some(_), ..
                    }) => "placeholder",
                    _ => "string",
                }
                .into(),
                invalid_types: Vec::new(),
                value_id: (row + order) as u64,
                cloud: None,
            };
            record(model, key, &definition, value.as_ref(), false);
        }
    }

    #[test]
    fn gateway_profiles_replace_lists_without_inheriting_predicates() {
        let base = || {
            let mut model = Model::default();
            file(
                &mut model,
                "application.yml",
                &[
                    ("inventory.service", Some(name("warehouse"))),
                    ("spring.cloud.gateway.routes[0].id", Some(name("orders"))),
                    (
                        "spring.cloud.gateway.routes[0].uri",
                        Some(reference("inventory.service")),
                    ),
                    (
                        "spring.cloud.gateway.routes[0].predicates[0]",
                        Some(Value::Path {
                            values: vec!["/orders/**".into()],
                        }),
                    ),
                    (
                        "spring.cloud.gateway.routes[0].predicates[1]",
                        Some(Value::Method {
                            values: vec!["GET".into()],
                        }),
                    ),
                    ("spring.cloud.gateway.routes[1].uri", Some(Value::External)),
                ],
            );
            file(
                &mut model,
                "application-dev.yml",
                &[
                    ("spring.cloud.gateway.routes[0].id", Some(name("only"))),
                    (
                        "spring.cloud.gateway.routes[0].uri",
                        Some(name("dev-orders")),
                    ),
                ],
            );
            file(
                &mut model,
                "application-prod.properties",
                &[("spring.cloud.gateway.routes", None)],
            );
            model
        };
        let cloud = read(base(), &[]);
        let [orders, direct] = cloud.routes.as_slice() else {
            panic!("Expected both base routes");
        };
        assert_eq!(orders.service.as_deref(), Some("warehouse"));
        assert_eq!(orders.paths, ["/orders/**"]);
        assert_eq!(orders.methods, ["GET"]);
        assert!(orders.uncertain && direct.external && direct.service.is_none());
        let cloud = read(base(), &["prod", "dev"]);
        let [dev] = cloud.routes.as_slice() else {
            panic!("Expected only the new route");
        };
        assert_eq!(dev.id.as_deref(), Some("only"));
        assert_eq!(dev.service.as_deref(), Some("dev-orders"));
        assert!(dev.paths.is_empty() && dev.methods.is_empty() && !dev.uncertain);
        assert!(dev.location.path.ends_with("application-dev.yml"));
        assert!(read(base(), &["dev", "prod"]).routes.is_empty());
    }

    #[test]
    fn bootstrap_is_only_a_fallback_and_imports_keep_their_document() {
        let mut model = Model::default();
        file(
            &mut model,
            "bootstrap.properties",
            &[
                (APPLICATION, Some(name("legacy"))),
                (NACOS_NAME, Some(reference(APPLICATION))),
                (
                    "spring.cloud.nacos.discovery.register-enabled",
                    Some(Value::Switch { enabled: false }),
                ),
            ],
        );
        file(
            &mut model,
            "application.yml",
            &[
                (APPLICATION, Some(name("orders"))),
                (
                    "spring.config.import[0]",
                    Some(Value::Imports {
                        values: vec![Kind::NacosConfig],
                    }),
                ),
                (
                    "spring.config.import[1]",
                    Some(Value::Imports {
                        values: vec![Kind::ConsulConfig],
                    }),
                ),
                (
                    "spring.cloud.consul.enabled",
                    Some(Value::Switch { enabled: false }),
                ),
                (
                    "spring.cloud.consul.discovery.register",
                    Some(Value::Switch { enabled: true }),
                ),
            ],
        );
        file(
            &mut model,
            "application-dev.yml",
            &[
                (
                    IMPORT,
                    Some(Value::Imports {
                        values: vec![Kind::ConfigServer],
                    }),
                ),
                (REGISTER, Some(Value::Switch { enabled: false })),
            ],
        );
        let cloud = read(model, &["dev"]);
        assert!(cloud.uncertain);
        let find = |kind| {
            cloud
                .sources
                .iter()
                .find(|source| source.kind == kind)
                .expect("Provider")
        };
        let service = find(Kind::NacosDiscovery)
            .service
            .as_ref()
            .expect("Registered name");
        assert_eq!(service.value.as_deref(), Some("orders"));
        assert!(service.uncertain && service.location.path.ends_with("bootstrap.properties"));
        assert_eq!(find(Kind::NacosDiscovery).register, Some(false));
        assert_eq!(find(Kind::ConsulDiscovery).register, Some(false));
        assert_eq!(find(Kind::ConsulDiscovery).enabled, Some(false));
        assert_eq!(find(Kind::ConsulConfig).enabled, Some(false));
        assert!(
            find(Kind::NacosConfig)
                .location
                .path
                .ends_with("application.yml")
        );
        assert!(
            find(Kind::ConfigServer)
                .location
                .path
                .ends_with("application-dev.yml")
        );
    }

    #[test]
    fn explicit_map_keys_allow_dotted_feign_contexts_only() {
        let mut model = Model::default();
        file(
            &mut model,
            "application.properties",
            &[
                (
                    "spring.cloud.openfeign.client.config[Client.v2].url",
                    Some(Value::External),
                ),
                (
                    "spring.cloud.openfeign.client.config[unsafe..v2].url",
                    Some(Value::External),
                ),
            ],
        );
        let cloud = read(model, &[]);
        assert_eq!(cloud.feign.len(), 1);
        assert!(
            cloud
                .feign
                .first()
                .is_some_and(|entry| entry.client == "Client.v2" && !entry.uncertain)
        );
    }

    #[test]
    fn feign_context_ids_are_case_sensitive_and_ambiguous_targets_are_unknown() {
        let mut model = Model::default();
        file(
            &mut model,
            "application.properties",
            &[
                (
                    "spring.cloud.openfeign.client.config.InventoryClient.url",
                    Some(Value::External),
                ),
                (
                    "spring.cloud.openfeign.client.config[inventory-client].url",
                    None,
                ),
                ("spring.application.name", Some(name("first"))),
                ("spring.application.na-me", Some(name("second"))),
                (
                    "spring.cloud.gateway.server.webflux.routes[0].id",
                    Some(name("duplicate")),
                ),
                (
                    "spring.cloud.gateway.server.webflux.routes[0].uri",
                    Some(name("first")),
                ),
                (
                    "spring.cloud.gateway.server.webflux.routes[1].id",
                    Some(name("duplicate")),
                ),
                (
                    "spring.cloud.gateway.server.webflux.routes[1].uri",
                    Some(name("second")),
                ),
                ("inventory.service", Some(reference("catalog.service"))),
                ("catalog.service", Some(reference("inventory.service"))),
                ("orders.service", Some(reference("missing.service"))),
            ],
        );
        let cloud = read(model, &[]);
        let application = cloud.application.expect("Application definition");
        assert!(application.uncertain && application.value.is_none());
        assert_eq!(cloud.routes.len(), 2);
        assert!(cloud.routes.iter().all(|route| route.uncertain));
        assert_eq!(cloud.feign.len(), 2);
        assert!(
            cloud
                .feign
                .iter()
                .any(|url| url.client == "InventoryClient" && !url.uncertain)
        );
        assert!(
            cloud
                .feign
                .iter()
                .any(|url| url.client == "inventory-client" && url.uncertain)
        );
        let cycle = cloud
            .properties
            .get("inventory.service")
            .expect("Reference cycle");
        assert!(cycle.uncertain && cycle.value.is_none());
        let fallback = cloud
            .properties
            .get("orders.service")
            .expect("Local fallback");
        assert_eq!(fallback.value.as_deref(), Some("fallback"));
        assert!(fallback.uncertain);
    }

    #[test]
    fn untrusted_payloads_are_not_route_targets_or_predicates() {
        let mut model = Model::default();
        file(
            &mut model,
            "application.yml",
            &[
                (
                    "spring.cloud.gateway.server.webmvc.routes-map.open.uri",
                    Some(name("bad://example.invalid")),
                ),
                (
                    "spring.cloud.gateway.server.webmvc.routes-map.open.predicates[0]",
                    Some(Value::Path {
                        values: vec!["//example.invalid".into()],
                    }),
                ),
                (
                    "spring.cloud.gateway.server.webmvc.routes-map.open.predicates[1]",
                    Some(Value::Method {
                        values: vec!["invalid".into()],
                    }),
                ),
                (
                    "spring.cloud.gateway.server.webmvc.routes-map.open.predicates[2]",
                    Some(Value::Path {
                        values: vec!["/api/sk-marker/**".into()],
                    }),
                ),
                ("app.api-key.service", Some(name("bad"))),
                ("client.password.service", Some(name("bad"))),
            ],
        );
        let cloud = read(model, &[]);
        let [route] = cloud.routes.as_slice() else {
            panic!("Expected the mapped route");
        };
        assert_eq!(route.id.as_deref(), Some("open"));
        assert!(route.uncertain && route.service.is_none());
        assert!(route.paths.is_empty() && route.methods.is_empty());
        assert!(cloud.properties.is_empty());
    }

    #[test]
    fn mvc_map_keys_preserve_spelling_and_replace_only_their_own_predicates() {
        let mut model = Model::default();
        file(
            &mut model,
            "application.yml",
            &[
                (
                    "spring.cloud.gateway.server.webmvc.routes-map.a-b.uri",
                    Some(name("alpha")),
                ),
                (
                    "spring.cloud.gateway.server.webmvc.routes-map.ab.uri",
                    Some(name("beta")),
                ),
                (
                    "spring.cloud.gateway.server.webmvc.routes-map.a-b.predicates[0]",
                    Some(Value::Path {
                        values: vec!["/alpha".into()],
                    }),
                ),
                (
                    "spring.cloud.gateway.server.webmvc.routes-map.a-b.predicates[1]",
                    Some(Value::Method {
                        values: vec!["GET".into()],
                    }),
                ),
            ],
        );
        file(
            &mut model,
            "application-dev.properties",
            &[(
                "spring.cloud.gateway.server.webmvc.routes-map[a-b].predicates[0]",
                Some(Value::Path {
                    values: vec!["/dev".into()],
                }),
            )],
        );
        let cloud = read(model, &["dev"]);
        let [alpha, beta] = cloud.routes.as_slice() else {
            panic!("Expected both map keys");
        };
        assert_eq!(alpha.id.as_deref(), Some("a-b"));
        assert_eq!(alpha.service.as_deref(), Some("alpha"));
        assert_eq!(beta.service.as_deref(), Some("beta"));
        assert_eq!(alpha.paths, ["/dev"]);
        assert!(alpha.methods.is_empty());
    }

    #[test]
    fn conflicting_gateway_version_switches_do_not_disable_all_routes() {
        let mut model = Model::default();
        file(
            &mut model,
            "application.properties",
            &[
                (
                    "spring.cloud.gateway.enabled",
                    Some(Value::Switch { enabled: false }),
                ),
                (
                    "spring.cloud.gateway.server.webflux.enabled",
                    Some(Value::Switch { enabled: true }),
                ),
                (
                    "spring.cloud.gateway.server.webflux.routes[0].uri",
                    Some(name("shop")),
                ),
            ],
        );
        let cloud = read(model, &[]);
        let [gateway] = cloud.sources.as_slice() else {
            panic!("Expected one gateway");
        };
        assert_eq!(gateway.enabled, None);
        assert!(gateway.uncertain);
    }
}
