use super::{
    SpringStatus,
    beans::{BeanIndex, Location, bean_name},
    configuration::{BindingKind, ConfigurationIndex},
    endpoints::EndpointIndex,
    graph::{Availability, BeanGraph, Confidence, InjectionKind},
};
use crate::{
    Project, WorktreeId,
    java_orm::{self, OrmIndex, Site, Table},
    java_project::{JavaImportStatus, JavaProjectSnapshot, identifier, qualified},
    navigation::Root,
    symbol_index::{can_inspect_source, pending_source_directory, prepare_sources_for_tree},
    trusted_worktrees::TrustedWorktrees,
};
use anyhow::{Result, ensure};
use gpui::{App, AppContext as _, AsyncApp, Context, Task, WeakEntity};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    sync::{Arc, Weak},
};

const MAX_TARGETS: usize = 256;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Relation {
    Handler,
    RequestMapping,
    ClassMapping,
    Controller,
    Contract,
    Bean,
    Injection,
    Configuration,
    Binding(BindingKind),
    Mapper,
    Statement,
    Entity,
    Attribute,
    Repository,
    Table,
    Column,
}

enum Target {
    Spring(Location),
    Configuration(Location),
    Mapping(Site),
    Catalog(Table),
}

pub struct RelatedSymbol {
    pub relation: Relation,
    pub name: String,
    pub module: String,
    pub uncertain: bool,
    target: Target,
    // An inherited mapping can disclose a controller even when the
    // interface itself is public. Validate all participating sources.
    inputs: Arc<[PathBuf]>,
}

impl RelatedSymbol {
    pub fn location(&self) -> Option<(&Path, lsp::Range)> {
        match &self.target {
            Target::Spring(site) | Target::Configuration(site) => Some((&site.path, site.range)),
            Target::Mapping(site) => Some((&site.path, site.range)),
            Target::Catalog(_) => None,
        }
    }

    pub fn table(&self) -> Option<&Table> {
        match &self.target {
            Target::Catalog(table) => Some(table),
            _ => None,
        }
    }
}

#[derive(Default)]
struct Candidates {
    rows: Vec<RelatedSymbol>,
    locations: BTreeSet<(PathBuf, lsp::Position, lsp::Position)>,
    incomplete: bool,
}

impl Candidates {
    fn assign_modules(&mut self, model: &JavaProjectSnapshot) {
        // The consumer of a property or inherited endpoint need not own its
        // declaration. The catalog has no source location of its own, so use
        // the declaring ORM site, the first input of every mapping.
        self.rows.retain_mut(|item| {
            let path = item
                .location()
                .map(|(path, _)| path)
                .or_else(|| item.inputs.first().map(PathBuf::as_path));
            let name = path
                .and_then(|path| model.source_ownership(path))
                .and_then(|(module, _)| {
                    module
                        .name
                        .as_deref()
                        .or_else(|| module.directory.file_name()?.to_str())
                })
                .filter(|name| {
                    !name.is_empty()
                        && name.len() <= 512
                        && !name.contains(['/', '\\'])
                        && !name.chars().any(char::is_control)
                });
            let Some(name) = name else {
                self.incomplete = true;
                return false;
            };
            item.module = name.to_owned();
            true
        });
    }

    fn push(&mut self, source: &Location, item: RelatedSymbol) {
        if self.rows.len() >= MAX_TARGETS {
            self.incomplete = true;
            return;
        }
        if let Some((path, range)) = item.location() {
            if (path == source.path && contains(range, source.range.start))
                || !self
                    .locations
                    .insert((path.to_owned(), range.start, range.end))
            {
                return;
            }
        } else if self.rows.iter().any(|row| row.table() == item.table()) {
            return;
        }
        self.rows.push(item);
    }

    fn endpoints(&mut self, source: &Location, index: &EndpointIndex) {
        let hits = index.at(&source.path, source.range.start);
        self.incomplete |= index.limited || index.omitted != 0;
        for id in hits {
            let Some(endpoint) = index.endpoints.get(id) else {
                continue;
            };
            if !qualified(&endpoint.controller)
                || !identifier(&endpoint.method)
                || endpoint.method.len() > 512
            {
                self.incomplete = true;
                continue;
            }
            let verb = if endpoint.methods.is_empty() {
                "ANY".into()
            } else {
                endpoint.methods.join("/")
            };
            let mut route = verb;
            // Several route templates can refer to the same Java declaration.
            // Keep a bounded set of searchable aliases even after site deduplication.
            for path in endpoint.paths.iter().take(8) {
                if super::endpoints::route_template(path) {
                    route.push(' ');
                    route.push_str(path);
                }
            }
            let handler = format!("{}.{}", short(&endpoint.controller), endpoint.method);
            let locations = [
                (Relation::Handler, Some(&endpoint.location)),
                (Relation::RequestMapping, Some(&endpoint.mapping)),
                (Relation::Contract, endpoint.contract.as_ref()),
                (Relation::Controller, Some(&endpoint.controller_location)),
                (Relation::ClassMapping, endpoint.type_mapping.as_ref()),
            ];
            let inputs: Arc<[PathBuf]> = locations
                .iter()
                .filter_map(|(_, location)| location.map(|site| site.path.clone()))
                .chain(std::iter::once(endpoint.declaration.path.clone()))
                .collect();
            for (relation, site) in locations {
                let Some(site) = site else { continue };
                let name = match relation {
                    Relation::Controller | Relation::ClassMapping => {
                        short(&endpoint.controller).to_owned()
                    }
                    Relation::Contract => endpoint.method.clone(),
                    Relation::RequestMapping => route.clone(),
                    _ => format!("{handler}  ·  {route}"),
                };
                self.push(
                    source,
                    RelatedSymbol {
                        relation,
                        name,
                        module: String::new(),
                        uncertain: endpoint.uncertain || !endpoint.conflicts.is_empty(),
                        target: Target::Spring(site.clone()),
                        inputs: inputs.clone(),
                    },
                );
            }
            if self.rows.len() >= MAX_TARGETS {
                self.incomplete = true;
                break;
            }
        }
    }

    fn beans(&mut self, source: &Location, graph: &BeanGraph) {
        self.incomplete |= graph.truncated;
        let beans = &graph.index.beans;
        let origins = graph
            .beans_at(&source.path, source.range.start)
            .collect::<BTreeSet<_>>();
        for id in origins {
            let Some(bean) = beans.get(id) else { continue };
            let hit = |point: &super::beans::Injection| {
                point
                    .location
                    .hit(&point.annotations, &source.path, source.range.start)
            };
            let injection = bean.injections.iter().any(hit);
            let Some(node) = graph.nodes.get(id) else {
                continue;
            };
            if node.availability == Availability::Excluded {
                continue;
            }
            let edges = graph.outgoing(id).iter().chain(graph.incoming(id).iter());
            for edge in edges.filter_map(|&edge| graph.edges.get(edge)) {
                if edge.confidence == Confidence::Excluded {
                    continue;
                }
                let Some(owner) = beans.get(edge.from) else {
                    continue;
                };
                let Some(point) = owner.injections.get(edge.injection) else {
                    continue;
                };
                if injection && (edge.from != id || !hit(point)) {
                    continue;
                }
                let Some(provider) = edge.to.and_then(|to| beans.get(to)) else {
                    if injection {
                        self.incomplete = true;
                    }
                    continue;
                };
                let incoming = edge.from != id;
                let ty = if incoming { &owner.ty } else { &provider.ty };
                let ty = ty.split('<').next().unwrap_or_default();
                if !qualified(ty) {
                    self.incomplete = true;
                    continue;
                }
                let ty = short(ty);
                let (relation, name, site) = if incoming {
                    (
                        Relation::Injection,
                        if point.name.len() <= 512 && identifier(&point.name) {
                            format!("{ty}.{}", point.name)
                        } else {
                            ty.to_owned()
                        },
                        &point.location,
                    )
                } else {
                    (
                        Relation::Bean,
                        if bean_name(&provider.name) {
                            format!("{}  ·  {ty}", provider.name)
                        } else {
                            ty.to_owned()
                        },
                        &provider.location,
                    )
                };
                self.push(
                    source,
                    RelatedSymbol {
                        relation,
                        name,
                        module: String::new(),
                        uncertain: edge.confidence != Confidence::Strong
                            || node.availability == Availability::Unknown,
                        target: Target::Spring(site.clone()),
                        inputs: Arc::from([
                            owner.location.path.clone(),
                            provider.location.path.clone(),
                            point.location.path.clone(),
                        ]),
                    },
                );
                if self.rows.len() >= MAX_TARGETS {
                    self.incomplete = true;
                    return;
                }
            }
        }
    }

    fn configuration(&mut self, source: &Location, index: &ConfigurationIndex) {
        self.incomplete |= index.limited || index.omitted != 0;
        index.visit_related(source, |key, location, binding, uncertain| {
            self.push(
                source,
                RelatedSymbol {
                    relation: binding.map_or(Relation::Configuration, Relation::Binding),
                    name: key.to_owned(),
                    module: String::new(),
                    uncertain,
                    inputs: Arc::from([location.path.clone()]),
                    target: Target::Configuration(location.clone()),
                },
            );
            self.rows.len() < MAX_TARGETS
        });
        self.incomplete |= self.rows.len() >= MAX_TARGETS;
    }
}

fn contains(range: lsp::Range, position: lsp::Position) -> bool {
    range.start == position || (range.start..range.end).contains(&position)
}

fn short(name: &str) -> &str {
    name.rsplit('.').next().unwrap_or(name)
}

impl Candidates {
    fn mappings(&mut self, source: &Location, index: &OrmIndex) {
        use java_orm::{Confidence as MappingConfidence, Kind};
        self.incomplete |= index.incomplete;
        let position = source.range.start;
        let mut hits = index.at(&source.path, position);
        let enclosing = hits
            .iter()
            .filter_map(|&id| index.rows.get(id))
            .filter(|row| row.primary.path == source.path)
            .filter_map(|row| index.enclosing_statement(&row.primary))
            .collect::<BTreeSet<_>>();
        for id in enclosing {
            if !hits.contains(&id) {
                hits.push(id);
            }
        }
        let statement = hits.iter().any(|&id| {
            index
                .rows
                .get(id)
                .is_some_and(|row| row.kind == Kind::Statement)
        });
        for id in hits {
            let Some(row) = index.rows.get(id) else {
                continue;
            };
            if row.kind == Kind::Issue || row.confidence == MappingConfidence::Unresolved {
                self.incomplete = true;
                continue;
            }
            if statement && row.kind == Kind::Parameter && row.primary.path != source.path {
                continue;
            }
            let inputs: Arc<[PathBuf]> = std::iter::once(&row.primary)
                .chain(&row.targets)
                .map(|site| site.path.clone())
                .collect();
            let reverse = row
                .targets
                .iter()
                .any(|site| site.path == source.path && contains(site.range, position));
            let sites = if reverse {
                std::slice::from_ref(&row.primary)
            } else {
                &row.targets[..]
            };
            for site in sites {
                let relation = match row.kind {
                    Kind::Mapper => Relation::Mapper,
                    Kind::Statement | Kind::Parameter
                        if site.path.extension().is_some_and(|ext| ext == "java") =>
                    {
                        Relation::Mapper
                    }
                    Kind::Statement | Kind::Parameter => Relation::Statement,
                    Kind::ResultMap | Kind::Attribute | Kind::Relation => Relation::Attribute,
                    Kind::Entity | Kind::Hibernate => Relation::Entity,
                    Kind::Repository | Kind::Derived | Kind::Native | Kind::Jpql => {
                        Relation::Repository
                    }
                    Kind::Issue => continue,
                };
                let name = if qualified(&row.title) {
                    row.title.clone()
                } else {
                    site.path
                        .file_name()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .into_owned()
                };
                self.push(
                    source,
                    RelatedSymbol {
                        relation,
                        name,
                        module: String::new(),
                        uncertain: row.confidence != MappingConfidence::Confirmed,
                        target: Target::Mapping(site.clone()),
                        inputs: inputs.clone(),
                    },
                );
            }
            if !index.incomplete
                && row.confidence != MappingConfidence::Ambiguous
                && let Some(table) = row.table.as_ref().filter(|table| table.explicit)
            {
                let name = [
                    table.catalog.as_deref(),
                    table.schema.as_deref(),
                    Some(table.name.as_str()),
                    table.column.as_deref(),
                ]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
                .join(".");
                self.push(
                    source,
                    RelatedSymbol {
                        relation: if table.column.is_some() {
                            Relation::Column
                        } else {
                            Relation::Table
                        },
                        name,
                        module: String::new(),
                        uncertain: row.confidence != MappingConfidence::Confirmed,
                        target: Target::Catalog(table.clone()),
                        inputs,
                    },
                );
            }
            if self.rows.len() >= MAX_TARGETS {
                self.incomplete = true;
                return;
            }
        }
    }
}

fn permitted(project: &Project, tree: WorktreeId, path: &Path, cx: &App) -> bool {
    let Some(key) = project.find_project_path(path, cx) else {
        return false;
    };
    key.worktree_id == tree
        && can_inspect_source(project, &key, false, cx)
        && project.absolute_path(&key, cx).as_deref() == Some(path)
        && project.get_open_buffer(&key, cx).is_none_or(|buffer| {
            let buffer = buffer.read(cx);
            !buffer.is_dirty() && !buffer.has_conflict()
        })
}

#[derive(PartialEq, Eq)]
struct SpringInput {
    epoch: u64,
    state: std::mem::Discriminant<SpringStatus>,
    generation: (u64, u64, bool),
}

impl SpringInput {
    fn capture(project: &Project, tree: WorktreeId, source: &Path) -> Option<Self> {
        if source.extension().is_some_and(|ext| ext == "xml") {
            return None;
        }
        let slot = project.spring_project(tree)?;
        Some(Self {
            epoch: slot.epoch,
            state: std::mem::discriminant(&slot.status),
            generation: slot.context_generation(),
        })
    }
}

pub struct RelatedSymbols {
    tree: WorktreeId,
    root: Root,
    source: PathBuf,
    project: Weak<JavaProjectSnapshot>,
    server: Weak<lsp::LanguageServer>,
    spring: Option<SpringInput>,
    beans: Option<Arc<BeanIndex>>,
    configuration: Option<Arc<ConfigurationIndex>>,
    mappings: Option<Arc<OrmIndex>>,
    items: Vec<RelatedSymbol>,
    pub incomplete: bool,
}

impl RelatedSymbols {
    pub fn items(&self) -> &[RelatedSymbol] {
        &self.items
    }

    pub fn current(&self, project: &Project, cx: &App) -> bool {
        if !available(project, self.tree, &self.source, cx)
            || Root::capture(project, self.tree, cx).as_ref() != Some(&self.root)
            || SpringInput::capture(project, self.tree, &self.source) != self.spring
            || !project.java_project(self.tree).is_some_and(|state| {
                state.status() == &JavaImportStatus::Ready
                    && state
                        .snapshot()
                        .is_some_and(|model| self.project.ptr_eq(&Arc::downgrade(model)))
            })
            || !project
                .java_projects_for_worktree(self.tree)
                .any(|(id, _)| {
                    project
                        .lsp_store()
                        .read(cx)
                        .language_server_for_id(id)
                        .is_some_and(|server| {
                            server.is_connected() && self.server.ptr_eq(&Arc::downgrade(&server))
                        })
                })
            || self
                .mappings
                .as_ref()
                .is_some_and(|index| !project.orm_current(index, cx))
        {
            return false;
        }
        self.beans.as_ref().is_none_or(|index| {
            project.spring_project(self.tree).is_some_and(|slot| {
                slot.serving()
                    && matches!(slot.status, SpringStatus::Ready | SpringStatus::Incomplete)
                    && !slot.has_unsaved_changes(cx)
                    && slot
                        .index
                        .as_ref()
                        .is_some_and(|active| Arc::ptr_eq(index, active))
                    && self.configuration.as_ref().is_none_or(|model| {
                        slot.configuration_generation() == model.generation
                            && slot
                                .configuration
                                .index
                                .as_ref()
                                .is_some_and(|active| Arc::ptr_eq(active, model))
                    })
            })
        })
    }

    pub fn usable(&self, id: usize, project: &Project, cx: &App) -> bool {
        self.current(project, cx)
            && self.items.get(id).is_some_and(|item| {
                item.inputs
                    .iter()
                    .all(|path| permitted(project, self.tree, path, cx))
            })
    }
}

fn available(project: &Project, tree: WorktreeId, source: &Path, cx: &App) -> bool {
    project.is_local()
        && !project.is_shared()
        && !project.is_disconnected(cx)
        && TrustedWorktrees::try_get_global(cx).is_some()
        && !TrustedWorktrees::has_restricted_worktrees(&project.worktree_store(), cx)
        && permitted(project, tree, source, cx)
}

async fn load<T: 'static>(task: Option<Task<Result<Arc<T>>>>) -> (Option<Arc<T>>, bool) {
    match task {
        Some(task) => match task.await {
            Ok(value) => (Some(value), false),
            Err(_) => (None, true),
        },
        None => (None, false),
    }
}

fn injection_edge(graph: &BeanGraph, source: &Location) -> Option<usize> {
    let owner = graph.at(&source.path, source.range.start)?;
    let bean = graph.index.beans.get(owner)?;
    if bean.factory || graph.truncated {
        return None;
    }
    graph.outgoing(owner).iter().copied().find(|&id| {
        graph
            .edges
            .get(id)
            .and_then(|edge| bean.injections.get(edge.injection))
            .is_some_and(|point| {
                point.location.path == source.path
                    && contains(point.location.range, source.range.start)
            })
    })
}

async fn needs_endpoints(
    project: &WeakEntity<Project>,
    tree: WorktreeId,
    source: &Location,
    graph: &Arc<BeanGraph>,
    cx: &mut AsyncApp,
) -> Result<bool> {
    let Some(edge) = injection_edge(graph, source) else {
        return Ok(true);
    };
    // Only JDT can prove a Spring injection is a constructor parameter or
    // field. A method parameter may also be inside an inherited handler.
    let members = project.update(cx, |project, cx| {
        project.load_spring_sites(tree, graph.clone(), vec![edge], cx)
    })?;
    members.await?;
    Ok(!matches!(
        graph.site(edge),
        InjectionKind::Constructor | InjectionKind::Field
    ))
}

async fn prepare(
    project: &WeakEntity<Project>,
    tree: WorktreeId,
    paths: BTreeSet<PathBuf>,
    cx: &mut AsyncApp,
) -> Result<bool> {
    let Some(owner) = project.upgrade() else {
        anyhow::bail!("Project closed");
    };
    let pending = owner.read_with(cx, |project, cx| {
        paths
            .into_iter()
            .filter(|path| {
                project.find_project_path(path, cx).is_some_and(|key| {
                    key.worktree_id == tree && pending_source_directory(project, &key, cx).is_some()
                })
            })
            .collect::<BTreeSet<_>>()
    });
    if pending.is_empty() {
        return Ok(true);
    }
    // Spring Tools sees the full classpath even when the worktree has only
    // loaded its root. Load metadata for candidate ancestors, never buffers.
    cx.update(|cx| {
        prepare_sources_for_tree(
            &owner,
            Some(tree),
            move |_, root, entry| {
                let directory = root.join(entry.as_std_path());
                pending
                    .range(directory.clone()..)
                    .next()
                    .is_some_and(|path| path.starts_with(&directory))
            },
            cx,
        )
    })
    .await
}

impl Project {
    pub fn java_related_symbols(
        &mut self,
        tree: WorktreeId,
        source: Location,
        cx: &mut Context<Self>,
    ) -> Task<Result<RelatedSymbols>> {
        let ready = self
            .java_project(tree)
            .filter(|state| state.status() == &JavaImportStatus::Ready)
            .and_then(|state| state.snapshot())
            .cloned();
        let Some(model) = ready else {
            return Task::ready(Err(anyhow::anyhow!("Java model unavailable")));
        };
        let Some(root) = Root::capture(self, tree, cx) else {
            return Task::ready(Err(anyhow::anyhow!("Related source unavailable")));
        };
        if !available(self, tree, &source.path, cx) {
            if !self.find_project_path(&source.path, cx).is_some_and(|key| {
                key.worktree_id == tree && pending_source_directory(self, &key, cx).is_some()
            }) {
                return Task::ready(Err(anyhow::anyhow!("Related source unavailable")));
            }
            return cx.spawn(async move |project, cx| {
                prepare(&project, tree, BTreeSet::from([source.path.clone()]), cx).await?;
                project
                    .update(cx, |project, cx| {
                        ensure!(
                            available(project, tree, &source.path, cx)
                                && Root::capture(project, tree, cx).as_ref() == Some(&root)
                                && project
                                    .java_project(tree)
                                    .and_then(|state| state.snapshot())
                                    .is_some_and(|active| Arc::ptr_eq(active, &model)),
                            "Related source changed"
                        );
                        anyhow::Ok(project.collect_related(tree, root, source, model, cx))
                    })??
                    .await
            });
        }
        self.collect_related(tree, root, source, model, cx)
    }

    fn collect_related(
        &mut self,
        tree: WorktreeId,
        root: Root,
        source: Location,
        model: Arc<JavaProjectSnapshot>,
        cx: &mut Context<Self>,
    ) -> Task<Result<RelatedSymbols>> {
        let Some(server_id) = self
            .java_projects_for_worktree(tree)
            .next()
            .map(|(id, _)| id)
        else {
            return Task::ready(Err(anyhow::anyhow!("Java server unavailable")));
        };
        let Ok(server) = self
            .lsp_store()
            .update(cx, |store, cx| store.trusted_jdt(server_id, tree, cx))
        else {
            return Task::ready(Err(anyhow::anyhow!("Java access expired")));
        };
        let java = source.path.extension().is_some_and(|ext| ext == "java");
        let spring = SpringInput::capture(self, tree, &source.path);
        let xml = source.path.extension().is_some_and(|ext| ext == "xml");
        let slot = self
            .spring_project(tree)
            .filter(|slot| slot.jdt == server_id);
        // The Java model is published before Spring finishes classpath discovery.
        // An empty module list is conclusive only once that scan has completed.
        let discovering = !xml
            && slot.is_none_or(|slot| {
                matches!(
                    slot.status,
                    SpringStatus::Importing | SpringStatus::Failed(_)
                )
            });
        let supported = !xml && slot.is_some_and(|slot| slot.supports_document(&source.path));
        let beans = if supported {
            self.current_bean_index(tree, cx).ok()
        } else {
            None
        };
        let incomplete = discovering
            || (supported
                && (beans.is_none()
                    || slot.is_some_and(|slot| slot.status == SpringStatus::Incomplete)));
        let graph = (java && beans.is_some())
            .then(|| self.spring_bean_graph_at(tree, Default::default(), Some(source.clone()), cx));
        let configuration = beans
            .as_ref()
            .is_some_and(|index| !java || index.has_configuration_source(&source.path))
            .then(|| self.spring_configuration(tree, cx));
        let mappings = java_orm::supports_mapping(&model, &source.path)
            .then(|| self.related_orm(source.path.clone(), cx));
        let mut result = RelatedSymbols {
            tree,
            root,
            source: source.path.clone(),
            project: Arc::downgrade(&model),
            server: Arc::downgrade(&server),
            spring,
            beans,
            configuration: None,
            mappings: None,
            items: Vec::new(),
            incomplete,
        };
        cx.spawn(async move |project, cx| {
            let (graph, graph_failed) = load(graph).await;
            let endpoints = if java && result.beans.is_some() {
                let needed = match &graph {
                    Some(graph) => needs_endpoints(&project, tree, &source, graph, cx).await?,
                    None => true,
                };
                if needed {
                    project.update(cx, |project, cx| {
                        ensure!(result.current(project, cx), "Spring index changed");
                        anyhow::Ok(Some(project.spring_endpoints(tree, cx)))
                    })??
                } else {
                    None
                }
            } else {
                None
            };
            let (
                (endpoints, endpoints_failed),
                (configuration, configuration_failed),
                (mappings, mappings_failed),
            ) = futures::join!(load(endpoints), load(configuration), load(mappings));
            result.incomplete |=
                graph_failed || endpoints_failed || configuration_failed || mappings_failed;
            result.configuration = configuration;
            result.mappings = mappings;
            let (mut result, mut candidates) = cx
                .background_spawn(async move {
                    let mut candidates = Candidates::default();
                    if let Some(index) = &result.beans {
                        candidates.incomplete |= index.omitted > 0;
                        if let Some(graph) = graph {
                            ensure!(Arc::ptr_eq(index, &graph.index), "Spring graph changed");
                            candidates.beans(&source, &graph);
                        }
                        if let Some(endpoints) = endpoints {
                            ensure!(
                                Arc::ptr_eq(index, &endpoints.index),
                                "Spring mappings changed"
                            );
                            candidates.endpoints(&source, &endpoints);
                        }
                        if let Some(configuration) = &result.configuration {
                            ensure!(
                                Arc::ptr_eq(index, &configuration.index),
                                "Configuration changed"
                            );
                            candidates.configuration(&source, configuration);
                        }
                    }
                    if let Some(mappings) = &result.mappings {
                        candidates.mappings(&source, mappings);
                    }
                    candidates.assign_modules(&model);
                    candidates.rows.sort_by(|left, right| {
                        left.relation
                            .cmp(&right.relation)
                            .then_with(|| left.uncertain.cmp(&right.uncertain))
                            .then_with(|| left.name.cmp(&right.name))
                            .then_with(|| left.module.cmp(&right.module))
                    });
                    anyhow::Ok((result, candidates))
                })
                .await?;
            let inputs = candidates
                .rows
                .iter()
                .flat_map(|item| item.inputs.iter().cloned())
                .collect();
            result.incomplete |= !prepare(&project, tree, inputs, cx).await?;
            project.read_with(cx, |project, cx| {
                ensure!(result.current(project, cx), "Java index changed");
                let mut checked = BTreeMap::new();
                let count = candidates.rows.len();
                candidates.rows.retain(|item| {
                    item.inputs.iter().all(|path| {
                        *checked
                            .entry(path.clone())
                            .or_insert_with(|| permitted(project, tree, path, cx))
                    })
                });
                result.incomplete |= count != candidates.rows.len();
                result.items = candidates.rows;
                result.incomplete |= candidates.incomplete;
                Ok(result)
            })?
        })
    }

    pub fn open_related_symbol(
        &mut self,
        symbols: &RelatedSymbols,
        id: usize,
        cx: &mut Context<Self>,
    ) -> Task<Result<crate::Location>> {
        let Some(item) = symbols
            .items
            .get(id)
            .filter(|_| symbols.usable(id, self, cx))
        else {
            return Task::ready(Err(anyhow::anyhow!("Related symbol expired")));
        };
        let tree = symbols.tree;
        match &item.target {
            Target::Spring(location) if let Some(index) = &symbols.beans => {
                self.open_spring_location(tree, index.revision, index, location.clone(), cx)
            }
            Target::Configuration(location) if let Some(index) = &symbols.configuration => {
                self.open_configuration_location(tree, index, location.clone(), cx)
            }
            Target::Mapping(site) if let Some(index) = &symbols.mappings => {
                self.open_orm_location(index, site, cx)
            }
            _ => Task::ready(Err(anyhow::anyhow!("Not an active source location"))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lsp::{Position, Range};

    fn location(file: &str, line: u32) -> Location {
        Location {
            path: file.into(),
            range: Range::new(Position::new(line, 0), Position::new(line, 5)),
        }
    }

    #[test]
    fn injection_scope_is_narrow_and_a_bean_has_reverse_locations() {
        let graph = BeanGraph::synthetic(5);
        let consumer = graph.index.beans.first().expect("consumer");
        let point = &consumer
            .injections
            .first()
            .expect("first injection")
            .location;
        let provider = graph.index.beans.get(1).expect("target");
        let edge = injection_edge(&graph, point).expect("exact injection");
        assert_eq!(graph.site(edge), InjectionKind::Unknown);
        assert!(injection_edge(&graph, &provider.location).is_none());
        let mut outside = point.clone();
        outside.range.start = outside.range.end;
        assert!(injection_edge(&graph, &outside).is_none());
        let mut hits = Candidates::default();
        hits.beans(point, &graph);
        assert_eq!(hits.rows.len(), 1);
        let hit = hits.rows.first().expect("unique candidate");
        assert_eq!(hit.relation, Relation::Bean);
        assert_eq!(
            hit.location(),
            Some((provider.location.path.as_path(), provider.location.range))
        );
        assert!(!hit.uncertain);
        let mut back = Candidates::default();
        back.beans(&provider.location, &graph);
        assert!(
            back.rows
                .iter()
                .any(|row| row.relation == Relation::Injection
                    && row.location() == Some((point.path.as_path(), point.range)))
        );
    }

    #[test]
    fn custom_bean_values_never_become_navigation_labels() {
        let mut graph = BeanGraph::synthetic(3);
        let inner = Arc::get_mut(&mut graph).expect("exclusive graph");
        let index = Arc::get_mut(&mut inner.index).expect("exclusive fixture");
        index.beans[1].name = "${runtime.value}".into();
        index.beans[0].injections[0].name = "unlisted=payload".into();
        let consumer = &graph.index.beans[0].injections[0].location;
        let provider = &graph.index.beans[1].location;
        for (source, label) in [(consumer, "Service00001"), (provider, "Service00000")] {
            let mut hits = Candidates::default();
            hits.beans(source, &graph);
            assert!(hits.rows.iter().any(|row| row.name == label));
            assert!(
                hits.rows.iter().all(
                    |row| !row.name.contains("runtime.value") && !row.name.contains("unlisted")
                )
            );
        }
    }

    #[test]
    fn endpoint_targets_distinguish_contract_handler_and_mapping_without_header_values() {
        let mut index = EndpointIndex::synthetic(2);
        let data = Arc::get_mut(&mut index).expect("exclusive");
        let contract = location("ItemApi.java", 22);
        let controller = location("ItemController.java", 3);
        for (id, row) in data.endpoints.iter_mut().enumerate() {
            row.location = location("ItemController.java", 7 + id as u32);
            row.controller_location = controller.clone();
            row.contract = Some(contract.clone());
            row.mapping = location("ItemApi.java", 21);
            row.headers.push("Custom-Header=unlisted-value".to_owned());
            row.conflicts.push(1 - id);
            row.path = "/items/${runtime.value}".into();
            row.paths = Arc::from([row.path.clone(), "/v2/items/{id}".to_string()]);
        }
        data.reindex_test_locations();
        let mut choices = Candidates::default();
        choices.endpoints(&contract, &index);
        assert_eq!(
            choices
                .rows
                .iter()
                .filter(|item| item.relation == Relation::Handler)
                .count(),
            2
        );
        assert_eq!(
            choices
                .rows
                .iter()
                .filter(|item| item.relation == Relation::Controller)
                .count(),
            1
        );
        assert!(choices.rows.iter().all(|item| item.uncertain
            && !item.name.contains("unlisted-value")
            && !item.name.contains("runtime.value")
            && item.location() != Some((contract.path.as_path(), contract.range))));
        assert!(
            choices
                .rows
                .iter()
                .filter(|item| item.relation == Relation::Handler)
                .all(|item| item.name.contains("/v2/items/{id}"))
        );
    }

    #[test]
    fn properties_and_fields_are_bidirectional_and_half_open() {
        let index = ConfigurationIndex::synthetic(3);
        let yaml = location("/sample/application.yml", 1);
        let field = location("/sample/ClientProperties.java", 1);
        for (source, destination, relation) in [
            (&yaml, &field, Relation::Binding(BindingKind::Field)),
            (&field, &yaml, Relation::Configuration),
        ] {
            let mut hits = Candidates::default();
            hits.configuration(source, &index);
            assert_eq!(hits.rows.len(), 1);
            let row = hits.rows.first().expect("location");
            assert_eq!(row.relation, relation);
            assert_eq!(row.name, "sample.item-1");
            assert_eq!(
                row.location(),
                Some((destination.path.as_path(), destination.range))
            );
            let mut outside = source.clone();
            outside.range.start = outside.range.end;
            let mut none = Candidates::default();
            none.configuration(&outside, &index);
            assert!(none.rows.is_empty());
        }
    }

    #[test]
    fn mapper_uses_the_statement_and_explicit_metadata_keeps_ambiguous_links_separate() {
        use java_orm::{Confidence, Kind, Row};
        let method = location("Mapper.java", 8);
        let mapping = location("Mapper.xml", 3);
        let to_site = |location: &Location| Site {
            module: "store".into(),
            path: location.path.clone(),
            range: location.range,
        };
        let row = Row {
            kind: Kind::Statement,
            title: "sample.ItemMapper.find".into(),
            detail: "unlisted-detail".into(),
            sql: Some("unlisted-query".into()),
            confidence: Confidence::Confirmed,
            primary: to_site(&mapping),
            targets: vec![to_site(&method)],
            table: Some(Table {
                name: "items".into(),
                schema: None,
                catalog: None,
                column: Some("id".into()),
                explicit: true,
            }),
        };
        let parameter = Row {
            kind: Kind::Parameter,
            primary: to_site(&location("Mapper.xml", 4)),
            ..row.clone()
        };
        let mut hits = Candidates::default();
        hits.mappings(&method, &OrmIndex::synthetic(vec![parameter, row.clone()]));
        assert_eq!(hits.rows.len(), 2);
        assert!(
            hits.rows
                .iter()
                .any(|item| item.relation == Relation::Statement
                    && item.location() == Some((mapping.path.as_path(), mapping.range)))
        );
        assert!(
            hits.rows
                .iter()
                .any(|item| item.relation == Relation::Column && item.name == "items.id")
        );
        assert!(hits.rows.iter().all(|item| !item.name.contains("unlisted")));
        let mut ambiguous = row;
        ambiguous.confidence = Confidence::Ambiguous;
        ambiguous.targets.push(to_site(&location("Other.java", 12)));
        let mut hits = Candidates::default();
        hits.mappings(&mapping, &OrmIndex::synthetic(vec![ambiguous]));
        assert_eq!(hits.rows.len(), 2);
        assert!(
            hits.rows
                .iter()
                .all(|item| item.uncertain && item.table().is_none())
        );
    }
}
