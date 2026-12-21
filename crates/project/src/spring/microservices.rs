//! Static links, classpath evidence and explicitly requested registry samples
//! have independent lifetimes. A client declaration never proves a service is up.
mod reader;
mod registry;
#[cfg(test)]
mod tests;
mod topology;

use super::{
    SpringStatus, beans::Location, classpath::Artifact, configuration::ConfigurationIndex,
    dashboard::BootMode, endpoints::EndpointIndex,
};
use crate::{Project, WorktreeId};
use anyhow::{Context as _, Result, ensure};
use gpui::{App, AppContext as _, Context, Task};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    sync::Arc,
};

pub use registry::{Observation, Provider};

pub(super) const ARTIFACTS: &[Artifact] = &[
    Artifact {
        group: "org.springframework.cloud",
        name: "spring-cloud-commons",
        marker: "org/springframework/cloud/client/discovery/DiscoveryClient.class",
    },
    Artifact {
        group: "org.springframework.cloud",
        name: "spring-cloud-context",
        marker: "org/springframework/cloud/context/config/annotation/RefreshScope.class",
    },
    Artifact {
        group: "org.springframework.cloud",
        name: "spring-cloud-openfeign-core",
        marker: "org/springframework/cloud/openfeign/FeignClient.class",
    },
    Artifact {
        group: "org.springframework.cloud",
        name: "spring-cloud-gateway-server",
        marker: "org/springframework/cloud/gateway/route/RouteDefinition.class",
    },
    Artifact {
        group: "org.springframework.cloud",
        name: "spring-cloud-gateway-server-mvc",
        marker: "org/springframework/cloud/gateway/server/mvc/handler/GatewayRouterFunctions.class",
    },
    Artifact {
        group: "org.springframework.cloud",
        name: "spring-cloud-loadbalancer",
        marker: "org/springframework/cloud/loadbalancer/core/ReactorServiceInstanceLoadBalancer.class",
    },
    Artifact {
        group: "org.springframework.cloud",
        name: "spring-cloud-consul-discovery",
        marker: "org/springframework/cloud/consul/discovery/ConsulDiscoveryClient.class",
    },
    Artifact {
        group: "org.springframework.cloud",
        name: "spring-cloud-consul-config",
        marker: "org/springframework/cloud/consul/config/ConsulConfigProperties.class",
    },
    Artifact {
        group: "org.springframework.cloud",
        name: "spring-cloud-config-client",
        marker: "org/springframework/cloud/config/client/ConfigClientProperties.class",
    },
    Artifact {
        group: "com.alibaba.cloud",
        name: "spring-cloud-starter-alibaba-nacos-discovery",
        marker: "com/alibaba/cloud/nacos/NacosDiscoveryProperties.class",
    },
    Artifact {
        group: "com.alibaba.cloud",
        name: "spring-alibaba-nacos-config",
        marker: "com/alibaba/cloud/nacos/NacosConfigProperties.class",
    },
];

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Kind {
    Service,
    Client,
    Mapping,
    Call,
    Route,
    Discovery,
    Configuration,
    LoadBalanced,
    RefreshScope,
    Build,
    Launch,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Evidence {
    Source,
    Configuration,
    Classpath,
    Dashboard,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Resolution {
    Declared,
    Candidate,
    Ambiguous,
    Unresolved,
    External,
    Disabled,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Link {
    pub module: String,
    pub title: String,
    pub location: Location,
}

#[derive(Clone, Debug)]
pub struct Row {
    pub module: String,
    pub kind: Kind,
    pub evidence: Evidence,
    pub resolution: Resolution,
    pub title: String,
    pub detail: String,
    pub service: Option<String>,
    pub location: Option<Location>,
    pub links: Vec<Link>,
}

fn safe_segment(value: &str) -> bool {
    super::configuration::cloud::safe_segment(value)
        && value
            .bytes()
            .filter(u8::is_ascii_alphanumeric)
            .take(32)
            .count()
            < 32
}

fn service_name(value: &str) -> bool {
    // A context that cannot be looked up in the client URL map must not
    // silently switch a direct call to service discovery.
    !value.is_empty()
        && value.len() <= 128
        && value.split('.').all(|part| {
            super::configuration::cloud::identifier(part)
                && safe_segment(part)
                && !part.ends_with('-')
        })
}

impl Row {
    pub fn probe_service(&self) -> Option<&str> {
        if matches!(self.resolution, Resolution::External | Resolution::Disabled)
            || !matches!(
                self.kind,
                Kind::Service
                    | Kind::Client
                    | Kind::Mapping
                    | Kind::Call
                    | Kind::Route
                    | Kind::Discovery
            )
        {
            return None;
        }
        self.service.as_deref().filter(|name| service_name(name))
    }
}

pub struct Microservices {
    pub tree: WorktreeId,
    pub profile: String,
    pub rows: Vec<Row>,
    pub limited: bool,
    pub omitted: usize,
    configuration: Option<Arc<ConfigurationIndex>>,
    terms: Vec<String>,
    by_file: BTreeMap<PathBuf, Vec<(lsp::Range, usize)>>,
}

impl std::fmt::Debug for Microservices {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Microservices")
            .field("tree", &self.tree)
            .field("rows", &self.rows.len())
            .field("limited", &self.limited)
            .finish_non_exhaustive()
    }
}

impl Microservices {
    fn new(
        tree: WorktreeId,
        profile: String,
        rows: Vec<Row>,
        configuration: Option<Arc<ConfigurationIndex>>,
        omitted: usize,
        limited: bool,
    ) -> Self {
        let mut by_file = BTreeMap::<PathBuf, Vec<(lsp::Range, usize)>>::new();
        let mut terms = Vec::with_capacity(rows.len());
        for (id, row) in rows.iter().enumerate() {
            let mut text = format!(
                "{} {} {} {} {:?} {:?} {:?}",
                row.module,
                row.title,
                row.detail,
                row.service.as_deref().unwrap_or_default(),
                row.evidence,
                row.kind,
                row.resolution
            );
            for link in &row.links {
                text.push(' ');
                text.push_str(&link.module);
                text.push(' ');
                text.push_str(&link.title);
            }
            for site in row
                .location
                .iter()
                .chain(row.links.iter().map(|link| &link.location))
            {
                by_file
                    .entry(site.path.clone())
                    .or_default()
                    .push((site.range, id));
            }
            terms.push(text.to_lowercase());
        }
        Self {
            tree,
            profile,
            rows,
            limited,
            omitted,
            configuration,
            terms,
            by_file,
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn synthetic(tree: WorktreeId, rows: Vec<Row>) -> Arc<Self> {
        Arc::new(Self::new(tree, String::new(), rows, None, 0, false))
    }

    /// Exact source hits precede reverse links into the same declaration.
    pub fn at(&self, path: &Path, position: lsp::Position) -> Vec<usize> {
        let mut direct = BTreeSet::new();
        let mut reverse = BTreeSet::new();
        for (range, id) in self.by_file.get(path).into_iter().flatten() {
            if range.start <= position && position < range.end {
                if self
                    .rows
                    .get(*id)
                    .and_then(|row| row.location.as_ref())
                    .is_some_and(|site| site.path == path && site.range == *range)
                {
                    direct.insert(*id);
                } else {
                    reverse.insert(*id);
                }
            }
        }
        direct
            .iter()
            .copied()
            .chain(reverse.difference(&direct).copied())
            .collect()
    }

    pub fn search(&self, query: &str, module: Option<&str>, kind: Option<Kind>) -> Vec<usize> {
        let text = query.trim().to_lowercase();
        self.rows
            .iter()
            .zip(&self.terms)
            .enumerate()
            .filter_map(|(id, (row, terms))| {
                (module.is_none_or(|name| name == row.module)
                    && kind.is_none_or(|k| k == row.kind)
                    && text.split_whitespace().all(|part| terms.contains(part)))
                .then_some(id)
            })
            .collect()
    }
}

type Loading = futures::future::Shared<Task<Result<Arc<reader::Analysis>, Arc<anyhow::Error>>>>;

#[derive(Default)]
pub(super) struct State {
    analysis: Option<Loading>,
}

#[derive(Clone)]
struct Launch {
    module: String,
    main: String,
    mode: BootMode,
    profiles: Vec<String>,
}

pub fn profiles(input: &str) -> Result<Vec<String>> {
    if input.trim().is_empty() {
        return Ok(Vec::new());
    }
    let names = input
        .split(',')
        .map(str::trim)
        .map(str::to_string)
        .collect::<Vec<_>>();
    ensure!(
        names.len() <= 16
            && names.iter().all(|name| !name.is_empty()
                && name.len() <= 64
                && name
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))),
        "{}",
        i18n::t("Use comma-separated Spring profile names.")
    );
    Ok(names)
}

fn stale() -> &'static str {
    i18n::t("The Spring project changed. Refresh Microservices Explorer.")
}

impl Project {
    fn microservice_sources(
        &mut self,
        tree: WorktreeId,
        cx: &mut Context<Self>,
    ) -> Result<Loading> {
        use futures::FutureExt as _;
        let beans = self.current_bean_index(tree, cx)?;
        let slot = self.spring_project(tree).context(stale())?;
        if let Some(task) = &slot.cloud.analysis {
            return Ok(task.clone());
        }
        let handle = self.worktree_for_id(tree, cx).context(stale())?;
        let lifetime = Arc::downgrade(&slot.endpoint_lifetime);
        let (scan, scan_task) = super::scan_channel(handle.clone(), lifetime.clone(), cx);
        let input = reader::Input {
            beans,
            modules: slot.modules.clone(),
            project: slot.snapshot.clone(),
            settings: super::source_settings(tree, cx).clone(),
            snapshot: handle.read(cx).snapshot(),
            other_roots: slot.other_roots.clone(),
            launch: slot.launch.clone(),
            lifetime,
            fs: self.fs().clone(),
            scan,
            executor: cx.background_executor().clone(),
        };
        let jdt = slot.jdt;
        let task = cx
            .background_spawn(async move {
                let _scan_task = scan_task;
                input.load().await.map(Arc::new).map_err(Arc::new)
            })
            .shared();
        self.spring
            .slots
            .get_mut(&jdt)
            .context(stale())?
            .cloud
            .analysis = Some(task.clone());
        Ok(task)
    }

    pub fn spring_microservices(
        &mut self,
        tree: WorktreeId,
        profile: String,
        cx: &mut Context<Self>,
    ) -> Task<Result<Arc<Microservices>>> {
        cx.spawn(async move |project, cx| {
            let selected = profiles(&profile)?;
            let (source, configuration, endpoints, dashboard) =
                project.update(cx, |p, cx| {
                    ensure!(!p.is_shared() && p.is_local(), "{}", stale());
                    let source = p.microservice_sources(tree, cx)?;
                    anyhow::Ok((
                        source,
                        p.spring_configuration(tree, cx),
                        p.spring_endpoints(tree, cx),
                        p.spring_dashboard(cx),
                    ))
                })??;
            let (source, configuration, endpoints) =
                futures::join!(source, configuration, endpoints);
            let configuration = configuration?;
            let (modules, mains, partial) = project.update(cx, |p, cx| {
                let index = p.current_bean_index(tree, cx)?;
                let slot = p.spring_project(tree).context(stale())?;
                ensure!(
                    !p.is_shared()
                        && Arc::ptr_eq(&configuration.index, &index)
                        && slot.configuration_generation() == configuration.generation,
                    "{}",
                    stale()
                );
                if let Ok(analysis) = &source {
                    ensure!(Arc::ptr_eq(&analysis.beans, &index), "{}", stale());
                }
                if let Ok(endpoints) = &endpoints {
                    ensure!(Arc::ptr_eq(&endpoints.index, &index), "{}", stale());
                }
                let result = (
                    slot.modules.clone(),
                    slot.main_classes.clone(),
                    slot.status == SpringStatus::Incomplete,
                );
                let jdt = slot.jdt;
                if (source.is_err() || source.as_ref().is_ok_and(|data| data.limited))
                    && let Some(slot) = p.spring.slots.get_mut(&jdt)
                {
                    slot.cloud.analysis = None;
                }
                anyhow::Ok(result)
            })??;
            let launches = dashboard.read_with(cx, |dashboard, cx| {
                dashboard
                    .apps(cx)
                    .into_iter()
                    .filter(|app| app.key.tree == tree)
                    .map(|app| Launch {
                        module: app.key.module,
                        main: app.key.main,
                        mode: app.config.mode,
                        profiles: app
                            .config
                            .profiles
                            .into_iter()
                            .filter(|name| !name.contains(',') && profiles(name).is_ok())
                            .take(16)
                            .collect(),
                    })
                    .collect::<Vec<_>>()
            });
            let index = cx
                .background_spawn(async move {
                    let input = topology::Input {
                        tree,
                        profiles: selected,
                        configuration,
                        endpoints: endpoints.ok(),
                        source: source.ok(),
                        modules,
                        mains,
                        launches,
                        partial,
                    };
                    Arc::new(input.build())
                })
                .await;
            project.update(cx, |p, cx| {
                p.check_microservices(&index, cx)?;
                Ok(index)
            })?
        })
    }

    pub fn microservices_current(&self, index: &Arc<Microservices>, cx: &App) -> bool {
        self.is_local()
            && !self.is_shared()
            && index.configuration.as_ref().is_some_and(|configuration| {
                self.spring_project(index.tree).is_some_and(|slot| {
                    slot.serving()
                        && !slot.has_unsaved_changes(cx)
                        && slot.configuration_generation() == configuration.generation
                        && slot
                            .configuration
                            .index
                            .as_ref()
                            .is_some_and(|current| Arc::ptr_eq(current, configuration))
                        && slot.index.as_ref().is_some_and(|beans| {
                            Arc::ptr_eq(&configuration.index, beans)
                                && beans.revision == slot.revision
                        })
                })
            })
    }

    fn check_microservices(&self, index: &Arc<Microservices>, cx: &mut App) -> Result<()> {
        ensure!(self.microservices_current(index, cx), "{}", stale());
        self.current_bean_index(index.tree, cx)?;
        Ok(())
    }

    pub fn open_microservice_location(
        &mut self,
        index: Arc<Microservices>,
        row: usize,
        target: Option<usize>,
        cx: &mut Context<Self>,
    ) -> Task<Result<crate::Location>> {
        let checked = (|| {
            self.check_microservices(&index, cx)?;
            let row = index.rows.get(row).context(stale())?;
            let site = match target {
                Some(id) => &row.links.get(id).context(stale())?.location,
                None => row.location.as_ref().context(stale())?,
            };
            let config = index.configuration.as_ref().context(stale())?;
            anyhow::Ok(self.open_verified_spring_location(
                index.tree,
                config.index.revision,
                &config.index,
                site.clone(),
                Some(config.clone()),
                cx,
            ))
        })();
        checked.unwrap_or_else(|error| Task::ready(Err(error)))
    }
}
