use super::reader::{Analysis, DeclarationKind, Fact};
use super::*;
use crate::spring::{
    Modules, SpringMainClass,
    configuration::cloud::{Cloud, Kind as SourceKind},
};

pub(super) struct Input {
    pub tree: WorktreeId,
    pub profiles: Vec<String>,
    pub configuration: Arc<ConfigurationIndex>,
    pub endpoints: Option<Arc<EndpointIndex>>,
    pub source: Option<Arc<Analysis>>,
    pub modules: Arc<Modules>,
    pub mains: Vec<SpringMainClass>,
    pub launches: Vec<Launch>,
    pub partial: bool,
}

fn destination(name: Option<&str>, cloud: &Cloud) -> (Option<String>, Option<Link>) {
    let Some(name) = name else {
        return (None, None);
    };
    if let Some(expression) = name.strip_prefix("${").and_then(|s| s.strip_suffix('}')) {
        let (key, default) = expression
            .split_once(':')
            .map_or((expression, None), |(key, default)| (key, Some(default)));
        if let Some(property) = cloud.properties.get(key) {
            return (
                property.value.clone().filter(|v| service_name(v)),
                Some(Link {
                    module: String::new(),
                    title: key.to_owned(),
                    location: property.location.clone(),
                }),
            );
        }
        return (
            default.filter(|id| service_name(id)).map(str::to_owned),
            None,
        );
    }
    (service_name(name).then(|| name.to_owned()), None)
}

fn description(kind: SourceKind) -> (&'static str, Kind) {
    match kind {
        SourceKind::Discovery => ("Spring Cloud Discovery", Kind::Discovery),
        SourceKind::ConsulDiscovery => ("Consul Discovery", Kind::Discovery),
        SourceKind::NacosDiscovery => ("Nacos Discovery", Kind::Discovery),
        SourceKind::GatewayDiscovery => ("Gateway Discovery Locator", Kind::Discovery),
        SourceKind::Gateway => ("Spring Cloud Gateway", Kind::Configuration),
        SourceKind::NacosConfig => ("Nacos Config", Kind::Configuration),
        SourceKind::ConsulConfig => ("Consul Config", Kind::Configuration),
        SourceKind::ConfigServer => ("Spring Cloud Config", Kind::Configuration),
    }
}

fn application(cloud: &Cloud) -> Option<&str> {
    cloud
        .application
        .as_ref()?
        .value
        .as_deref()
        .filter(|value| service_name(value))
}

fn disabled(cloud: &Cloud) -> bool {
    cloud
        .sources
        .iter()
        .any(|s| s.kind == SourceKind::Discovery && s.enabled == Some(false))
}

const LIMIT: usize = 16384;
const LINK_LIMIT: usize = 32;

#[derive(Default)]
struct Topology {
    rows: Vec<Row>,
    services: BTreeMap<String, Vec<usize>>,
    endpoints: BTreeMap<(String, String), Vec<(String, Link)>>,
    omitted: usize,
}

impl Topology {
    fn push(&mut self, row: Row) {
        if self.rows.len() >= LIMIT {
            self.omitted = self.omitted.saturating_add(1);
        } else {
            self.rows.push(row);
        }
    }

    fn link(&mut self, row: &mut Row, link: Link) {
        if row
            .links
            .iter()
            .any(|l| l.location == link.location && l.module == link.module)
            || row.location.as_ref() == Some(&link.location)
        {
            return;
        }
        if row.links.len() >= LINK_LIMIT {
            self.omitted = self.omitted.saturating_add(1);
        } else {
            row.links.push(link);
        }
    }

    fn register(&mut self, module: &str, cloud: &Cloud, mains: &[SpringMainClass]) {
        let name = application(cloud);
        let declared = cloud.application.as_ref();
        let mut row = Row {
            module: module.to_owned(),
            kind: Kind::Service,
            evidence: if declared.is_some() {
                Evidence::Configuration
            } else {
                Evidence::Source
            },
            resolution: if name.is_none() {
                Resolution::Unresolved
            } else if declared.is_some_and(|value| value.uncertain)
                || mains.len() > 1
                || cloud.uncertain
            {
                Resolution::Candidate
            } else {
                Resolution::Declared
            },
            title: name.unwrap_or(module).to_owned(),
            detail: if declared.is_some() {
                "spring.application.name".to_owned()
            } else {
                module.to_owned()
            },
            service: name.map(str::to_owned),
            location: declared
                .map(|entry| entry.location.clone())
                .or_else(|| mains.first().map(|m| m.location.clone())),
            links: Vec::new(),
        };
        for main in mains {
            self.link(
                &mut row,
                Link {
                    title: main.ty.clone(),
                    module: module.into(),
                    location: main.location.clone(),
                },
            );
        }
        let mut identities = BTreeSet::new();
        let mut provider_configured = false;
        for source in &cloud.sources {
            if !matches!(
                source.kind,
                SourceKind::NacosDiscovery | SourceKind::ConsulDiscovery
            ) {
                continue;
            }
            provider_configured = true;
            if source.enabled == Some(false) || source.register == Some(false) {
                continue;
            }
            if let Some(alias) = &source.service {
                self.link(
                    &mut row,
                    Link {
                        title: description(source.kind).0.into(),
                        module: module.into(),
                        location: alias.location.clone(),
                    },
                );
                if let Some(value) = alias.value.as_deref().filter(|id| service_name(id)) {
                    identities.insert(value.to_owned());
                }
            } else if let Some(value) = name {
                identities.insert(value.to_owned());
            }
        }
        if !provider_configured && let Some(name) = name {
            identities.insert(name.to_owned());
        }
        // If a provider chooses another registration ID, the application name
        // cannot identify this module in the registry. Probe its discovery row.
        if provider_configured
            && (identities.len() != 1 || !name.is_some_and(|id| identities.contains(id)))
        {
            row.service = None;
        }
        // Turning off auto-registration only affects inbound discovery. The
        // same application can still call other services as a client.
        let registration_off = disabled(cloud)
            || cloud
                .sources
                .iter()
                .any(|s| s.kind == SourceKind::Discovery && s.register == Some(false));
        if registration_off || provider_configured && identities.is_empty() {
            if registration_off
                || cloud
                    .sources
                    .iter()
                    .filter(|s| {
                        matches!(
                            s.kind,
                            SourceKind::NacosDiscovery | SourceKind::ConsulDiscovery
                        )
                    })
                    .all(|s| s.enabled == Some(false) || s.register == Some(false))
            {
                row.resolution = Resolution::Disabled;
            }
        } else if self.rows.len() < LIMIT {
            for identity in identities {
                self.services
                    .entry(identity)
                    .or_default()
                    .push(self.rows.len());
            }
        }
        self.push(row);
    }

    fn connect(&mut self, row: &mut Row, contract: Option<(&str, &str)>) {
        let Some(service) = &row.service else {
            return;
        };
        if matches!(row.resolution, Resolution::Disabled | Resolution::External) {
            return;
        }
        let Some(ids) = self.services.get(service) else {
            return;
        };
        let count = ids.len();
        let ids = ids.iter().copied().take(LINK_LIMIT).collect::<Vec<_>>();
        let reverse = row.location.as_ref().map(|location| Link {
            module: row.module.clone(),
            title: row.title.clone(),
            location: location.clone(),
        });
        let mut endpoints = 0;
        self.omitted += count.saturating_sub(ids.len());
        for id in ids {
            let Some(target) = self.rows.get_mut(id) else {
                continue;
            };
            if let Some(link) = &reverse {
                if target.links.len() < LINK_LIMIT {
                    target.links.push(link.clone());
                } else {
                    self.omitted += 1;
                }
            }
            let module = target.module.clone();
            let local = target.location.clone().map(|location| Link {
                module: module.clone(),
                title: target.title.clone(),
                location,
            });
            if let Some(link) = local {
                self.link(row, link);
            }
            if let Some((verb, path)) = contract {
                let matches = self
                    .endpoints
                    .get(&(module, path.into()))
                    .into_iter()
                    .flatten()
                    .filter_map(|(method, link)| (method == verb || method == "*").then_some(link))
                    .take(LINK_LIMIT + 1)
                    .cloned()
                    .collect::<Vec<_>>();
                endpoints += matches.len();
                for link in matches {
                    self.link(row, link);
                }
            }
        }
        row.resolution = if count > 1 || endpoints > 1 {
            Resolution::Ambiguous
        } else {
            Resolution::Candidate
        };
    }

    fn configuration(&mut self, module: &str, cloud: &Cloud) {
        let app = application(cloud);
        for source in &cloud.sources {
            let (title, kind) = description(source.kind);
            let fallback = matches!(
                source.kind,
                SourceKind::NacosDiscovery | SourceKind::ConsulDiscovery
            )
            .then_some(app)
            .flatten();
            let service = source
                .service
                .as_ref()
                .map_or(fallback, |name| name.value.as_deref())
                .filter(|s| service_name(s));
            let disabled = source.enabled == Some(false)
                || source.register == Some(false)
                || kind == Kind::Discovery && disabled(cloud);
            let mut detail = vec![module.to_owned()];
            if let Some(enabled) = source.enabled {
                detail.push(format!("enabled = {enabled}"));
            }
            if let Some(register) = source.register {
                detail.push(format!("register = {register}"));
            }
            if let Some(service) = service {
                detail.push(service.to_owned());
            }
            let mut row = Row {
                module: module.into(),
                kind,
                evidence: Evidence::Configuration,
                resolution: if disabled {
                    Resolution::Disabled
                } else if source.uncertain {
                    Resolution::Candidate
                } else {
                    Resolution::Declared
                },
                title: title.into(),
                detail: detail.join(" · "),
                service: service.map(str::to_owned),
                location: Some(source.location.clone()),
                links: vec![],
            };
            if let Some(name) = &source.service {
                self.link(
                    &mut row,
                    Link {
                        module: module.into(),
                        title: title.into(),
                        location: name.location.clone(),
                    },
                );
            }
            self.push(row);
        }
        for route in &cloud.routes {
            let service = route.service.as_deref().filter(|s| service_name(s));
            let target = if route.external {
                i18n::t("External target")
            } else {
                service.unwrap_or("?")
            };
            let method = if route.methods.is_empty() {
                "*".to_owned()
            } else {
                route.methods.join(", ")
            };
            let mut row = Row {
                kind: Kind::Route,
                evidence: Evidence::Configuration,
                module: module.into(),
                title: format!("{} → {target}", route.id.as_deref().unwrap_or("Gateway")),
                detail: format!(
                    "{} · {method} {}",
                    app.unwrap_or(module),
                    route.paths.join(", ")
                ),
                resolution: if route.external {
                    Resolution::External
                } else if cloud
                    .sources
                    .iter()
                    .any(|s| s.kind == SourceKind::Gateway && s.enabled == Some(false))
                    || disabled(cloud)
                {
                    Resolution::Disabled
                } else {
                    Resolution::Unresolved
                },
                location: Some(route.location.clone()),
                service: service.map(str::to_owned),
                links: vec![],
            };
            if route.uncertain {
                row.detail.push_str(" · ");
                row.detail.push_str(i18n::t("Conditional route"));
            }
            // Filters may rewrite the incoming path before a backend sees it.
            self.connect(&mut row, None);
            self.push(row);
        }
    }

    fn declaration(&mut self, fact: &Fact, cloud: &Cloud) {
        let module = &fact.module;
        let owner = if let Some(method) = &fact.method {
            format!("{}.{method}", fact.owner)
        } else {
            fact.owner.clone()
        };
        let annotation = match fact.kind {
            DeclarationKind::LoadBalanced => Some((Kind::LoadBalanced, "@LoadBalanced")),
            DeclarationKind::RefreshScope => Some((Kind::RefreshScope, "@RefreshScope")),
            DeclarationKind::Discovery => Some((Kind::Discovery, "@EnableDiscoveryClient")),
            DeclarationKind::EnableFeign => Some((Kind::Configuration, "@EnableFeignClients")),
            _ => None,
        };
        if let Some((kind, title)) = annotation {
            self.push(Row {
                kind,
                module: module.clone(),
                title: title.into(),
                detail: owner,
                evidence: Evidence::Source,
                resolution: if fact.uncertain {
                    Resolution::Candidate
                } else {
                    Resolution::Declared
                },
                location: Some(fact.site.clone()),
                service: None,
                links: vec![],
            });
            return;
        }
        let (service, property) = destination(fact.service.as_deref(), cloud);
        let context_id = fact
            .context_id
            .as_deref()
            .map(|id| destination(Some(id), cloud).0)
            .unwrap_or_else(|| service.clone());
        let service = if fact.context_id.is_some() && context_id.is_none() {
            None
        } else {
            service
        };
        let url = context_id
            .as_deref()
            .and_then(|context| cloud.feign.iter().find(|url| url.client == context));
        let fixed = fact.fixed_url || url.is_some();
        let label = if fixed {
            i18n::t("Direct URL")
        } else {
            service.as_deref().unwrap_or("?")
        };
        let mut detail = vec![owner];
        if let Some(context) = &context_id {
            detail.push(format!("contextId = {context}"));
        }
        if fact.uncertain || url.is_some_and(|item| item.uncertain) {
            detail.push(i18n::t("Depends on configuration").to_owned());
        }
        let contract = fact.verb.as_deref().zip(fact.path.as_deref());
        let route = contract
            .map(|(verb, path)| format!(" · {verb} {path}"))
            .unwrap_or_default();
        let mut row = Row {
            module: module.clone(),
            kind: match fact.kind {
                DeclarationKind::Client => Kind::Client,
                DeclarationKind::Mapping => Kind::Mapping,
                _ => Kind::Call,
            },
            evidence: Evidence::Source,
            title: format!("{} → {label}{route}", application(cloud).unwrap_or(module)),
            detail: detail.join(" · "),
            resolution: if fixed {
                Resolution::External
            } else if disabled(cloud) {
                Resolution::Disabled
            } else {
                Resolution::Unresolved
            },
            service,
            location: Some(fact.site.clone()),
            links: vec![],
        };
        for link in fact.client.iter().chain(fact.mapping.iter()) {
            self.link(&mut row, link.clone());
        }
        if let Some(mut link) = property {
            link.module = module.clone();
            self.link(&mut row, link);
        }
        if let Some(override_url) = url {
            self.link(
                &mut row,
                Link {
                    module: module.clone(),
                    title: "Feign URL".into(),
                    location: override_url.location.clone(),
                },
            );
        }
        self.connect(&mut row, contract);
        self.push(row);
    }
}

impl Input {
    pub(super) fn build(self) -> Microservices {
        let mut topology = Topology::default();
        let mut configs = BTreeMap::new();
        let mut omitted = self.configuration.omitted;
        let mut limited = self.partial
            || self.configuration.limited
            || self.source.is_none()
            || self.endpoints.is_none();
        if let Some(index) = &self.endpoints {
            limited |= index.limited;
            omitted = omitted.saturating_add(index.omitted);
            for endpoint in index.endpoints.iter().filter(|e| !e.test) {
                let methods = if endpoint.methods.is_empty() {
                    vec!["*".to_owned()]
                } else {
                    endpoint.methods.clone()
                };
                for method in methods {
                    topology
                        .endpoints
                        .entry((endpoint.module.clone(), endpoint.path.clone()))
                        .or_default()
                        .push((
                            method.clone(),
                            Link {
                                module: endpoint.module.clone(),
                                title: format!(
                                    "{method} {} · {}.{}",
                                    endpoint.path, endpoint.controller, endpoint.method
                                ),
                                location: endpoint.location.clone(),
                            },
                        ));
                }
            }
        }
        for module in self.modules.values() {
            let name = &module.name;
            let config = self.configuration.cloud(name, &self.profiles);
            let mains = self
                .mains
                .iter()
                .filter(|main| main.module == *name)
                .cloned()
                .collect::<Vec<_>>();
            if config.application.is_some() || !mains.is_empty() || !config.routes.is_empty() {
                topology.register(name, &config, &mains);
            }
            for (artifact, version) in module.framework_extensions() {
                let detail = version
                    .as_ref()
                    .map_or_else(|| name.clone(), |version| format!("{name} · {version}"));
                topology.push(Row {
                    kind: Kind::Build,
                    evidence: Evidence::Classpath,
                    resolution: Resolution::Declared,
                    module: name.clone(),
                    title: (*artifact).into(),
                    detail,
                    service: None,
                    location: None,
                    links: vec![],
                });
            }
            configs.insert(name.clone(), config);
        }
        for (name, cloud) in &configs {
            topology.configuration(name, cloud);
        }
        if let Some(source) = self.source {
            limited |= source.limited;
            omitted = omitted.saturating_add(source.omitted);
            for fact in &source.facts {
                if let Some(cloud) = configs.get(&fact.module) {
                    topology.declaration(fact, cloud);
                } else {
                    omitted = omitted.saturating_add(1);
                }
            }
        }
        for launch in self.launches {
            let main = self
                .mains
                .iter()
                .find(|main| main.module == launch.module && main.ty == launch.main);
            let Some(main) = main else {
                continue;
            };
            topology.push(Row {
                kind: Kind::Launch,
                evidence: Evidence::Dashboard,
                module: launch.module.clone(),
                resolution: Resolution::Declared,
                title: launch.main,
                detail: if launch.profiles.is_empty() {
                    format!("{:?}", launch.mode)
                } else {
                    format!("{:?} · {}", launch.mode, launch.profiles.join(", "))
                },
                // Dashboard profiles and private launch overrides can name a
                // different service than the current static profile selection.
                service: None,
                location: Some(main.location.clone()),
                links: vec![],
            });
        }
        omitted = omitted.saturating_add(topology.omitted);
        Microservices::new(
            self.tree,
            self.profiles.join(","),
            topology.rows,
            Some(self.configuration),
            omitted,
            limited || omitted != 0,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::spring::configuration::cloud::{Name, Source};

    fn location(path: &str) -> Location {
        Location {
            path: path.into(),
            range: lsp::Range::new(lsp::Position::new(0, 0), lsp::Position::new(0, 10)),
        }
    }

    fn service(name: &str) -> Cloud {
        Cloud {
            application: Some(Name {
                value: Some(name.to_owned()),
                location: location("application.yml"),
                uncertain: false,
            }),
            ..Default::default()
        }
    }

    fn source(kind: SourceKind) -> Source {
        Source {
            kind,
            enabled: None,
            register: None,
            service: None,
            location: location("application.properties"),
            uncertain: false,
        }
    }

    fn call(target: &str) -> Fact {
        Fact {
            module: "orders".into(),
            kind: DeclarationKind::Call,
            owner: "sample.Order".into(),
            method: Some("buy".into()),
            service: Some(target.into()),
            context_id: Some("stock".into()),
            fixed_url: false,
            verb: Some("GET".into()),
            path: Some("/stock/{id}".into()),
            site: location("Order.java"),
            client: None,
            mapping: None,
            uncertain: false,
        }
    }

    #[test]
    fn turning_off_registration_does_not_disable_outgoing_calls() {
        let mut model = Topology::default();
        let mut orders = service("orders");
        let mut registration = source(SourceKind::Discovery);
        registration.register = Some(false);
        orders.sources.push(registration);
        model.register("orders", &orders, &[]);
        model.register("inventory", &service("inventory"), &[]);
        model.declaration(&call("inventory"), &orders);
        assert!(!model.services.contains_key("orders"));
        assert!(
            model
                .rows
                .last()
                .is_some_and(|row| row.resolution == Resolution::Candidate)
        );
    }

    #[test]
    fn provider_specific_aliases_and_direct_urls_do_not_invent_local_targets() {
        let mut cloud = service("backend");
        let mut consul = source(SourceKind::ConsulDiscovery);
        consul.service = Some(Name {
            value: Some("inventory".into()),
            location: location("consul.yml"),
            uncertain: false,
        });
        cloud.sources.push(consul);
        let mut model = Topology::default();
        model.register("warehouse", &cloud, &[]);
        assert!(!model.services.contains_key("backend"));
        assert!(
            model
                .rows
                .first()
                .is_some_and(|row| row.probe_service().is_none())
        );
        model.configuration("warehouse", &cloud);
        assert!(
            model
                .rows
                .last()
                .is_some_and(|row| row.probe_service() == Some("inventory"))
        );
        let order = service("order");
        model.declaration(&call("inventory"), &order);
        assert!(
            model
                .rows
                .last()
                .is_some_and(|row| row.resolution == Resolution::Candidate
                    && row.links.iter().any(|link| link.module == "warehouse"))
        );
        let mut direct = call("inventory");
        direct.fixed_url = true;
        model.declaration(&direct, &order);
        assert!(
            model
                .rows
                .last()
                .is_some_and(|row| row.resolution == Resolution::External
                    && row.links.is_empty()
                    && row.probe_service().is_none())
        );
    }

    #[test]
    fn a_redacted_context_cannot_fall_back_to_the_service_id() {
        let mut model = Topology::default();
        model.register("inventory", &service("inventory"), &[]);
        let mut redacted = call("inventory");
        redacted.context_id = Some("client.2.v".into());
        model.declaration(&redacted, &service("orders"));
        assert!(
            model
                .rows
                .last()
                .is_some_and(|row| row.links.is_empty() && row.probe_service().is_none())
        );
        redacted.context_id = Some(String::new());
        model.declaration(&redacted, &service("orders"));
        assert!(
            model
                .rows
                .last()
                .is_some_and(|row| row.links.is_empty() && row.probe_service().is_none())
        );
    }

    #[test]
    fn unresolved_placeholders_and_unmatched_profiles_never_select_a_random_module() {
        let mut model = Topology::default();
        let cloud = service("orders");
        model.register("a", &service("inventory"), &[]);
        model.register("b", &service("inventory"), &[]);
        model.declaration(&call("${target.service}"), &cloud);
        assert!(
            model.rows.last().is_some_and(
                |row| row.resolution == Resolution::Unresolved && row.service.is_none()
            )
        );
        model.declaration(&call("${target.service:inventory}"), &cloud);
        assert!(
            model
                .rows
                .last()
                .is_some_and(|row| row.resolution == Resolution::Ambiguous && row.links.len() == 2)
        );
    }
}
