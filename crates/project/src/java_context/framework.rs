mod relations;

use super::{Batch, Fact, Operation, Query, Scope};
use crate::{
    Project, WorktreeId,
    java_orm::{self, Confidence as MappingConfidence, Kind, OrmIndex, Row, Site},
    spring::{
        SpringStatus,
        beans::{Bean, Location},
        configuration::{BindingKind, ConfigurationIndex, IssueKind, Setting},
        endpoints::{EndpointIndex, Filter, Origin as EndpointOrigin},
        graph::{Availability, BeanGraph, Confidence, Origin, Reason},
    },
};
use anyhow::Result;
use futures::{FutureExt as _, TryFutureExt as _};
use gpui::{App, AppContext as _, Context, Task};
use lsp::{Position, Range};
use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet},
    path::Path,
    sync::Arc,
};

enum Index {
    Graph(Arc<BeanGraph>),
    Endpoints(Arc<EndpointIndex>),
    Configuration(Arc<ConfigurationIndex>),
    Persistence(Arc<OrmIndex>),
}

impl Index {
    fn current(&self, project: &Project, tree: WorktreeId, cx: &App) -> bool {
        let beans = match self {
            Self::Persistence(index) => return project.orm_current(index, cx),
            Self::Graph(graph) => &graph.index,
            Self::Endpoints(index) => &index.index,
            Self::Configuration(index) => &index.index,
        };
        project.spring_project(tree).is_some_and(|slot| {
            matches!(slot.status, SpringStatus::Ready | SpringStatus::Incomplete)
                && !slot.has_unsaved_changes(cx)
                && slot.index.as_ref().is_some_and(|live| Arc::ptr_eq(live, beans))
                && !matches!(self, Self::Configuration(index) if slot.configuration_generation() != index.generation)
        })
    }

    fn project(&self, selection: &Selection, operation: Operation) -> Batch {
        let mut batch = Batch::default();
        let incomplete = match self {
            Self::Graph(graph) => {
                selection.beans(graph, operation, &mut batch);
                graph.truncated || graph.index.omitted > 0
            }
            Self::Endpoints(index) => {
                selection.endpoints(index, &mut batch);
                index.limited || index.omitted > 0 || index.index.omitted > 0
            }
            Self::Configuration(index) => {
                selection.configuration(index, operation, &mut batch);
                index.limited || index.omitted > 0 || index.index.omitted > 0
            }
            Self::Persistence(index) => {
                selection.entities(index, &mut batch);
                index.incomplete
            }
        };
        if incomplete {
            batch.reasons.insert("framework_index_incomplete");
        }
        if batch.rows.is_empty() && batch.reasons.is_empty() {
            batch.reasons.insert("no_semantic_match");
        }
        batch
    }
}

pub(super) fn collect(
    project: &mut Project,
    scope: Scope,
    query: Query,
    cx: &mut Context<Project>,
) -> Task<Result<Batch>> {
    let unavailable = |reason| Task::ready(Ok(Batch::unavailable(reason)));
    let Some(model) = &scope.model else {
        return unavailable("java_model_unavailable");
    };
    let position = if query.line.is_some() || query.column.is_some() {
        let Ok(position) = scope.position(&query) else {
            return unavailable("invalid_position");
        };
        Some(position)
    } else {
        None
    };
    let tree = scope.tree;
    let mut incomplete = false;
    if query.operation != Operation::EntityImpact {
        let Some(slot) = project.spring_project(tree) else {
            return unavailable("spring_unavailable");
        };
        if slot.revision != model.revision || slot.has_unsaved_changes(cx) {
            return unavailable("spring_index_stale");
        }
        match slot.status {
            SpringStatus::Ready => {}
            SpringStatus::Incomplete => incomplete = true,
            SpringStatus::NoSpring => return unavailable("not_spring_project"),
            SpringStatus::NotConfigured => return unavailable("spring_not_configured"),
            SpringStatus::Failed(_) => return unavailable("spring_unavailable"),
            _ => return unavailable("spring_index_pending"),
        }
    }
    let request = match query.operation {
        Operation::Beans | Operation::Injections | Operation::BeanGraph => {
            let source = position.map(|point| Location {
                path: scope.path.clone(),
                range: Range::new(point, point),
            });
            project
                .spring_bean_graph_at(tree, Default::default(), source, cx)
                .map_ok(Index::Graph)
                .boxed_local()
        }
        Operation::Endpoints => project
            .spring_endpoints(tree, cx)
            .map_ok(Index::Endpoints)
            .boxed_local(),
        Operation::Configuration | Operation::PropertyUsages => project
            .spring_configuration(tree, cx)
            .map_ok(Index::Configuration)
            .boxed_local(),
        Operation::EntityImpact => {
            if !java_orm::supported(&scope.path) {
                return unavailable("orm_java_or_xml_required");
            }
            let input = scope.clone();
            project
                .java_context_orm(
                    scope.path.clone(),
                    Arc::new(move |path| input.allows(path)),
                    cx,
                )
                .map_ok(Index::Persistence)
                .boxed_local()
        }
        _ => return unavailable("unsupported_operation"),
    };
    cx.spawn(async move |project, cx| {
        let Ok(index) = request.await else {
            return Ok(Batch::unavailable(match query.operation {
                Operation::EntityImpact => "orm_index_unavailable",
                Operation::Endpoints => "endpoint_index_unavailable",
                Operation::Configuration | Operation::PropertyUsages => {
                    "configuration_index_unavailable"
                }
                _ => "spring_index_unavailable",
            }));
        };
        let (index, batch) = cx
            .background_spawn(async move {
                let access = RefCell::new(BTreeMap::new());
                // A binding or inherited handler may live in a public library
                // while its consuming module is private. Never trust the name
                // alone, including when it resolves to more than one directory.
                let mut modules = BTreeMap::new();
                if query.operation != Operation::EntityImpact {
                    for module in scope.model.iter().flat_map(|model| model.modules()) {
                        if let Some(name) = module.name.as_deref() {
                            modules
                                .entry(name)
                                .and_modify(|visible| *visible = false)
                                .or_insert_with(|| scope.allows(&module.directory));
                        }
                    }
                }
                let selection = Selection {
                    path: &scope.path,
                    name: query.name.as_deref(),
                    position,
                    allows_module: &|name| modules.get(name) == Some(&true),
                    allows: &|path| {
                        if let Some(visible) = access.borrow().get(path) {
                            return *visible;
                        }
                        let visible = scope.allows(path);
                        access.borrow_mut().insert(path.to_path_buf(), visible);
                        visible
                    },
                };
                let mut batch = index.project(&selection, query.operation);
                if incomplete {
                    batch.reasons.insert("framework_index_incomplete");
                }
                for row in &mut batch.rows {
                    row.module = scope.module(&row.path);
                }
                (index, batch)
            })
            .await;
        if !project.read_with(cx, |project, cx| index.current(project, tree, cx))? {
            return Ok(Batch::unavailable("framework_index_stale"));
        }
        Ok(batch)
    })
}

struct Selection<'a> {
    path: &'a Path,
    name: Option<&'a str>,
    position: Option<Position>,
    allows: &'a dyn Fn(&Path) -> bool,
    allows_module: &'a dyn Fn(&str) -> bool,
}

fn identifier(value: &str) -> bool {
    value.starts_with(|c: char| c.is_alphabetic() || matches!(c, '_' | '$'))
        && value
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '_' | '$'))
}

fn qualified(value: &str) -> bool {
    value.len() <= 512 && value.split('.').all(identifier)
}

fn bean_name(value: &str) -> bool {
    value.len() <= 512 && value.split(['.', '-']).all(identifier)
}

fn matches_type(ty: &str, name: &str) -> bool {
    ty == name || ty.rsplit_once('.').is_some_and(|(_, short)| short == name)
}

fn matches_bean(bean: &Bean, name: &str) -> bool {
    bean.name == name
        || bean.aliases.iter().any(|alias| alias == name)
        || matches_type(&bean.ty, name)
        || bean.supertypes.iter().any(|ty| matches_type(ty, name))
}

fn bean_reason(reason: Reason) -> &'static str {
    match reason {
        Reason::Unique => "unique",
        Reason::Qualifier => "qualifier",
        Reason::Primary => "primary",
        Reason::Name => "name",
        Reason::Multiple => "multiple",
        Reason::Alternative => "alternative",
        Reason::Conditional => "conditional",
        Reason::FactoryProduct => "factory_product",
        Reason::Missing => "missing",
        Reason::Collection => "collection",
        Reason::Deferred => "deferred",
        Reason::Unsupported => "unsupported",
        Reason::Inactive => "inactive",
        Reason::SelfReference => "self_reference",
        Reason::Limit => "limit",
    }
}

fn spring_fact(
    kind: &'static str,
    name: &str,
    site: &Location,
    source: &'static str,
    confidence: &'static str,
) -> Fact {
    let mut fact = Fact::new(kind, name, &site.path, source, confidence);
    fact.range = Some(site.range);
    fact
}

impl Selection<'_> {
    fn visible_module(&self, name: &str, batch: &mut Batch) -> bool {
        if !(self.allows_module)(name) {
            batch.reasons.insert("framework_source_filtered");
            return false;
        }
        true
    }

    fn visible(&self, path: &Path, batch: &mut Batch) -> bool {
        if !(self.allows)(path) {
            batch.reasons.insert("framework_source_filtered");
            return false;
        }
        true
    }

    fn beans(&self, graph: &BeanGraph, operation: Operation, batch: &mut Batch) {
        let beans = &graph.index.beans;
        let at = self.position.and_then(|point| graph.at(self.path, point));
        // BeanGraph::at deliberately returns no single answer for overlapping
        // declarations. Retain visible alternatives for an explicit choice.
        let declarations = self
            .position
            .filter(|_| at.is_none())
            .map(|point| {
                graph
                    .index
                    .beans_at(self.path, point)
                    .into_iter()
                    .filter(|bean| {
                        (self.allows_module)(&bean.module) && (self.allows)(&bean.location.path)
                    })
                    .map(std::ptr::from_ref)
                    .collect::<BTreeSet<_>>()
            })
            .unwrap_or_default();
        let ambiguous = declarations.len() > 1;
        if ambiguous {
            batch.reasons.insert("bean_ambiguous");
        }
        let in_scope = |id: usize| {
            if self.position.is_some() {
                at == Some(id)
                    || beans
                        .get(id)
                        .is_some_and(|bean| declarations.contains(&std::ptr::from_ref(bean)))
            } else {
                beans
                    .get(id)
                    .is_some_and(|bean| bean.location.path.starts_with(self.path))
            }
        };
        if operation != Operation::Injections {
            for (id, (bean, node)) in beans.iter().zip(&graph.nodes).enumerate() {
                if !in_scope(id)
                    || !self.name.is_none_or(|name| matches_bean(bean, name))
                    || !self.visible_module(&bean.module, batch)
                    || !self.visible(&bean.location.path, batch)
                {
                    continue;
                }
                if !bean_name(&bean.name) || !qualified(&bean.ty) {
                    batch.reasons.insert("unsupported_identifier");
                    continue;
                }
                let origin = match node.origin {
                    Origin::Component => "component",
                    Origin::Configuration => "configuration",
                    Origin::FactoryMethod => "factory_method",
                    Origin::FactoryBean => "factory_bean",
                    Origin::AutoConfiguration => "auto_configuration",
                    Origin::Unknown => "unknown",
                };
                let availability = match node.availability {
                    Availability::Included => "included",
                    Availability::Excluded => "excluded",
                    Availability::Unknown => {
                        batch.reasons.insert("bean_condition_unknown");
                        "unknown"
                    }
                };
                let mut fact = spring_fact(
                    "bean",
                    &bean.name,
                    &bean.location,
                    "spring_tools",
                    if ambiguous { "candidate" } else { "declared" },
                )
                .with("type", &bean.ty)
                .with("origin", origin)
                .with("availability", availability)
                .with("primary", bean.primary.to_string());
                if let Some(parent) = node.configuration.and_then(|id| beans.get(id)) {
                    if !self.visible_module(&parent.module, batch)
                        || !self.visible(&parent.location.path, batch)
                    {
                        continue;
                    }
                    fact.related = Some((parent.location.path.clone(), parent.location.range));
                }
                if !batch.push(fact) {
                    return;
                }
            }
        }
        if operation == Operation::Beans {
            return;
        }

        let hits = self
            .position
            .map(|position| graph.index.injections_at(self.path, position));
        // Spring builds consecutive edges for a single injection. Matching one
        // candidate must retain the other candidates and their selection reasons.
        for edges in graph
            .edges
            .chunk_by(|a, b| a.from == b.from && a.injection == b.injection)
        {
            let Some(first) = edges.first() else { continue };
            let Some(owner) = beans.get(first.from) else {
                continue;
            };
            let Some(point) = owner.injections.get(first.injection) else {
                continue;
            };
            let targets = || {
                edges
                    .iter()
                    .filter_map(|edge| edge.to.and_then(|id| beans.get(id)))
            };
            let anchored = if let Some(hits) = hits.as_ref().filter(|hits| !hits.is_empty()) {
                hits.iter().any(|(_, hit)| std::ptr::eq(*hit, point))
            } else {
                in_scope(first.from) || edges.iter().any(|edge| edge.to.is_some_and(in_scope))
            };
            if !anchored
                || !self.name.is_none_or(|name| {
                    matches_bean(owner, name)
                        || point.name == name
                        || matches_type(&point.ty, name)
                        || targets().any(|bean| {
                            matches_bean(bean, name)
                                && (self.allows_module)(&bean.module)
                                && (self.allows)(&bean.location.path)
                        })
                })
                || !self.visible_module(&owner.module, batch)
                || !self.visible(&owner.location.path, batch)
                || !self.visible(&point.location.path, batch)
            {
                continue;
            }
            if !bean_name(&owner.name) || !identifier(&point.name) || point.name.len() > 512 {
                batch.reasons.insert("unsupported_identifier");
                continue;
            }
            for edge in edges {
                let confidence = match edge.confidence {
                    Confidence::Strong => "inferred",
                    Confidence::Possible => "candidate",
                    Confidence::Unknown | Confidence::Excluded => "unknown",
                };
                let mut fact = spring_fact(
                    "injection",
                    &point.name,
                    &point.location,
                    "spring_bean_graph",
                    confidence,
                )
                .with("from", &owner.name)
                .with("reason", bean_reason(edge.reason))
                .with("cycle", edge.cycle.to_string());
                if qualified(&point.ty) {
                    fact = fact.with("type", &point.ty);
                }
                if let Some(target) = edge.to.and_then(|id| beans.get(id)) {
                    if !self.visible_module(&target.module, batch)
                        || !self.visible(&target.location.path, batch)
                    {
                        continue;
                    }
                    if !bean_name(&target.name) || !qualified(&target.ty) {
                        batch.reasons.insert("unsupported_identifier");
                        continue;
                    }
                    fact = fact
                        .with("to", &target.name)
                        .with("target_type", &target.ty);
                    fact.related = Some((target.location.path.clone(), target.location.range));
                }
                if edge.confidence == Confidence::Unknown {
                    batch.reasons.insert("bean_unresolved");
                } else if edge.reason == Reason::Multiple {
                    batch.reasons.insert("bean_ambiguous");
                }
                if !batch.push(fact) {
                    return;
                }
            }
        }
    }
}

fn route_template(value: &str) -> bool {
    if value.len() > 512 || !value.starts_with('/') || value.contains("//") {
        return false;
    }
    value.split('/').all(|segment| {
        if let Some(variable) = segment.strip_prefix('{').and_then(|s| s.strip_suffix('}')) {
            return identifier(variable.strip_prefix('*').unwrap_or(variable));
        }
        !matches!(segment, "." | "..")
            && segment
                .chars()
                .all(|c| c.is_alphanumeric() || matches!(c, '-' | '_' | '.' | '*'))
    })
}

const HTTP_METHODS: &[&str] = &[
    "GET", "POST", "PUT", "PATCH", "DELETE", "HEAD", "OPTIONS", "TRACE", "ANY",
];

fn property_key(value: &str) -> bool {
    value.len() <= 512
        && value.split('.').all(|part| {
            let mut parts = part.split('[');
            let valid = |segment: &str| {
                !segment.is_empty()
                    && segment
                        .chars()
                        .all(|c| c.is_alphanumeric() || matches!(c, '-' | '_'))
            };
            parts.next().is_some_and(valid)
                && parts.all(|suffix| suffix.strip_suffix(']').is_some_and(valid))
        })
}

fn matches_property(setting: &Setting, name: &str) -> bool {
    setting.key == name
        || (!setting.environment.is_empty() && setting.environment == name)
        || (!setting.key.contains('[')
            && setting
                .key
                .replace(['-', '_'], "")
                .eq_ignore_ascii_case(&name.replace(['-', '_'], "")))
}

impl Selection<'_> {
    fn endpoints(&self, index: &EndpointIndex, batch: &mut Batch) {
        let hits = self.position.map(|point| index.at(self.path, point));
        let terms = self.name.unwrap_or_default();
        let verb = terms.split_whitespace().find_map(|term| {
            HTTP_METHODS
                .iter()
                .copied()
                .find(|verb| verb.eq_ignore_ascii_case(term))
        });
        for id in index.search(terms, None, Filter::All) {
            let Some(endpoint) = index.endpoints.get(id) else {
                continue;
            };
            let sources = || {
                [
                    &endpoint.location,
                    &endpoint.controller_location,
                    &endpoint.declaration,
                    &endpoint.mapping,
                ]
                .into_iter()
                .chain(&endpoint.contract)
                .chain(&endpoint.type_mapping)
            };
            if !hits.as_ref().map_or_else(
                || sources().any(|site| site.path.starts_with(self.path)),
                |hits| hits.binary_search(&id).is_ok(),
            ) || !terms.split_whitespace().all(|term| {
                if term.starts_with('/') {
                    // The explorer also allows substring matches. Accept exact
                    // paths or its template matches, never /items/1 for /items/10.
                    return endpoint.path == term
                        || (endpoint.path.contains(['{', '*']) && !endpoint.path.contains(term));
                }
                matches_type(&endpoint.controller, term)
                    || endpoint.method == term
                    || verb.is_some_and(|verb| verb.eq_ignore_ascii_case(term))
            }) || !self.visible_module(&endpoint.module, batch)
                || !sources().all(|site| self.visible(&site.path, batch))
            {
                continue;
            }
            if !qualified(&endpoint.controller)
                || !identifier(&endpoint.method)
                || endpoint.method.len() > 512
            {
                batch.reasons.insert("unsupported_identifier");
                continue;
            }
            let origin = match endpoint.origin {
                EndpointOrigin::Direct => "direct",
                EndpointOrigin::Composed => "composed",
                EndpointOrigin::Inherited => "inherited",
                EndpointOrigin::Functional => "functional",
                EndpointOrigin::Indexed => "indexed",
            };
            let safe_route = route_template(&endpoint.path);
            let confidence = if !safe_route {
                batch.reasons.insert("endpoint_route_filtered");
                "unknown"
            } else if !endpoint.conflicts.is_empty() {
                batch.reasons.insert("endpoint_ambiguous");
                "candidate"
            } else if endpoint.uncertain {
                batch.reasons.insert("endpoint_uncertain");
                "candidate"
            } else {
                "declared"
            };
            let constrained = !endpoint.params.is_empty()
                || !endpoint.headers.is_empty()
                || !endpoint.consumes.is_empty()
                || !endpoint.produces.is_empty()
                || endpoint.version.is_some();
            let methods = endpoint
                .methods
                .iter()
                .map(String::as_str)
                .chain(endpoint.methods.is_empty().then_some("ANY"));
            for method in methods {
                if !HTTP_METHODS.contains(&method) {
                    batch.reasons.insert("endpoint_method_unavailable");
                    continue;
                }
                if method != "ANY" && verb.is_some_and(|verb| verb != method) {
                    continue;
                }
                let mut fact = spring_fact(
                    "endpoint",
                    &endpoint.method,
                    &endpoint.location,
                    "spring_endpoints",
                    confidence,
                )
                .with("controller", &endpoint.controller)
                .with("http", method)
                .with("origin", origin)
                .with("constrained", constrained.to_string());
                if safe_route {
                    fact = fact.with("route", &endpoint.path);
                }
                fact.related = Some((endpoint.mapping.path.clone(), endpoint.mapping.range));
                if !batch.push(fact) {
                    return;
                }
            }
            if self.position.is_some() {
                let mut owner = spring_fact(
                    "controller",
                    &endpoint.controller,
                    &endpoint.controller_location,
                    "spring_endpoints",
                    confidence,
                )
                .with("handler", &endpoint.method);
                owner.related = Some((endpoint.location.path.clone(), endpoint.location.range));
                if !batch.push(owner) {
                    return;
                }
            }
        }
    }

    fn configuration(&self, index: &ConfigurationIndex, operation: Operation, batch: &mut Batch) {
        let keys = self.position.map(|point| index.at(self.path, point));
        let consumers = index.modules_for(self.path);
        let modules = if consumers.is_empty() {
            &index.modules
        } else {
            &consumers
        };
        // Empty selections ask the Boot index to apply project defaults. Do not
        // read process environment values or simulate a running application.
        for module in modules {
            if !self.visible_module(module, batch) {
                continue;
            }
            let Ok(settings) = index.compare(module, "", "", "") else {
                batch.reasons.insert("configuration_module_unavailable");
                continue;
            };
            for setting in settings {
                if !self
                    .name
                    .is_none_or(|name| matches_property(&setting, name))
                    || !keys.as_ref().is_none_or(|keys| keys.contains(&setting.key))
                    || !setting
                        .bindings
                        .iter()
                        .map(|binding| &binding.location)
                        .chain(
                            setting
                                .before
                                .iter()
                                .filter_map(|source| source.location.as_ref()),
                        )
                        .any(|site| site.path.starts_with(self.path))
                {
                    continue;
                }
                if !self.setting(&setting, module, operation, batch) {
                    return;
                }
            }
        }
    }

    fn setting(
        &self,
        setting: &Setting,
        module: &str,
        operation: Operation,
        batch: &mut Batch,
    ) -> bool {
        if setting.sensitive() || !property_key(&setting.key) {
            batch.reasons.insert("configuration_key_filtered");
            return true;
        }
        let unresolved = setting.uncertain
            || setting.problems.iter().any(|problem| {
                matches!(
                    problem.kind,
                    IssueKind::Unsupported | IssueKind::Parse | IssueKind::Unknown
                )
            });
        let ambiguous = setting
            .problems
            .iter()
            .any(|problem| matches!(problem.kind, IssueKind::Conflict | IssueKind::Duplicate));
        let fact = |kind, location| {
            let mut fact = spring_fact(
                kind,
                &setting.key,
                location,
                "spring_configuration",
                if unresolved {
                    "unknown"
                } else if ambiguous {
                    "candidate"
                } else {
                    "declared"
                },
            );
            if bean_name(module) {
                fact = fact.with("consumer", module);
            }
            fact
        };
        if unresolved {
            batch.reasons.insert("configuration_uncertain");
        }
        if ambiguous {
            batch.reasons.insert("configuration_ambiguous");
        }
        let winner = setting
            .before
            .first()
            .and_then(|source| source.location.as_ref());
        if let Some(site) = winner {
            if !self.visible(&site.path, batch) {
                return true;
            }
        } else {
            batch.reasons.insert("configuration_source_unresolved");
        }
        if operation == Operation::Configuration {
            for (rank, source) in setting.before.iter().enumerate() {
                let Some(location) = &source.location else {
                    continue;
                };
                if !self.visible(&location.path, batch) {
                    continue;
                }
                let property = || {
                    fact("property", location)
                        .with("precedence", (rank + 1).to_string())
                        .with("deprecated", setting.deprecated.to_string())
                };
                let mut linked = false;
                if self.position.is_some() {
                    for binding in &setting.bindings {
                        if !self.visible(&binding.location.path, batch) {
                            continue;
                        }
                        let mut row = property().with("binding", binding_kind(binding.kind));
                        row.related = Some((binding.location.path.clone(), binding.location.range));
                        if !batch.push(row) {
                            return false;
                        }
                        linked = true;
                    }
                }
                if !linked && !batch.push(property()) {
                    return false;
                }
            }
        } else {
            for binding in &setting.bindings {
                if !self.visible(&binding.location.path, batch) {
                    continue;
                }
                let mut row = fact("property_usage", &binding.location)
                    .with("binding", binding_kind(binding.kind));
                row.related = winner.map(|site| (site.path.clone(), site.range));
                if !batch.push(row) {
                    return false;
                }
            }
        }
        true
    }
}

fn binding_kind(kind: BindingKind) -> &'static str {
    match kind {
        BindingKind::Field => "field",
        BindingKind::Value => "value",
        BindingKind::Prefix => "prefix",
        BindingKind::Enable => "enable",
        BindingKind::PropertySource => "property_source",
    }
}

fn site_key(site: &Site) -> (&Path, Position, Position) {
    (&site.path, site.range.start, site.range.end)
}

fn mapping_kind(kind: Kind) -> Option<&'static str> {
    Some(match kind {
        Kind::Entity | Kind::Hibernate => "entity",
        Kind::Repository => "repository",
        Kind::Derived => "derived_query",
        Kind::Jpql => "jpql",
        Kind::Native => "native_sql",
        Kind::Statement => "statement",
        Kind::ResultMap => "result_map",
        Kind::Mapper => "mapper",
        Kind::Relation => "relation",
        Kind::Attribute | Kind::Parameter | Kind::Issue => return None,
    })
}

fn mapping_fact(row: &Row, entity: &Row, confidence: MappingConfidence, batch: &mut Batch) -> bool {
    let Some(kind) = mapping_kind(row.kind) else {
        return true;
    };
    if !qualified(&row.title) {
        batch.reasons.insert("unsupported_identifier");
        return true;
    }
    let confidence = match confidence.max(entity.confidence) {
        MappingConfidence::Confirmed if kind == "entity" => "declared",
        MappingConfidence::Confirmed => "resolved",
        MappingConfidence::Inferred => "inferred",
        MappingConfidence::Ambiguous => {
            batch.reasons.insert("orm_mapping_ambiguous");
            "candidate"
        }
        MappingConfidence::Unresolved => {
            batch.reasons.insert("orm_mapping_unresolved");
            "unknown"
        }
    };
    let mut fact = Fact::new(kind, &row.title, &row.primary.path, "java_orm", confidence);
    fact.range = Some(row.primary.range);
    if kind != "entity" {
        fact = fact.with("entity", &entity.title);
        fact.related = Some((entity.primary.path.clone(), entity.primary.range));
    }
    batch.push(fact)
}

impl Selection<'_> {
    fn entities(&self, index: &OrmIndex, batch: &mut Batch) {
        let mapped = self.persistence_links(index, batch);
        let rows = &index.rows;
        let visible = |row: &Row| {
            (self.allows)(&row.primary.path)
                && row.targets.iter().all(|site| (self.allows)(&site.path))
        };
        let mut declarations = BTreeSet::new();
        let mut classes = BTreeMap::new();
        for (id, row) in rows.iter().enumerate() {
            if !matches!(row.kind, Kind::Entity | Kind::Hibernate) {
                continue;
            }
            if !visible(row) {
                batch.reasons.insert("framework_source_filtered");
                continue;
            }
            // Only the Entity row carries a Java class name or JPA alias in
            // detail. Other details and the full-text index may contain SQL.
            if !qualified(&row.title)
                || !self.name.is_none_or(|name| {
                    matches_type(&row.title, name)
                        || (qualified(&row.detail) && matches_type(&row.detail, name))
                })
            {
                continue;
            }
            declarations.insert(id);
            classes.insert(site_key(&row.primary), id);
            if row.primary.path.extension().is_some_and(|ext| ext == "xml") {
                for target in &row.targets {
                    classes.entry(site_key(target)).or_insert(id);
                }
            }
        }
        if declarations.is_empty() {
            if !mapped {
                batch.reasons.insert("orm_entity_unavailable");
            }
            return;
        }

        let mut links = BTreeMap::new();
        let mut repositories = BTreeMap::new();
        let mut results = BTreeMap::new();
        for (id, row) in rows.iter().enumerate() {
            if links.len() >= super::MAX_ROWS {
                batch.reasons.insert("row_limit");
                break;
            }
            if !matches!(
                row.kind,
                Kind::Repository
                    | Kind::Jpql
                    | Kind::Native
                    | Kind::Statement
                    | Kind::Mapper
                    | Kind::Relation
                    | Kind::ResultMap
                    | Kind::Derived
            ) {
                continue;
            }
            if !visible(row) {
                batch.reasons.insert("framework_source_filtered");
                continue;
            }
            for entity in row
                .targets
                .iter()
                .filter_map(|site| classes.get(&site_key(site)).copied())
            {
                links.insert((entity, id), row.confidence);
                if row.kind == Kind::Repository {
                    repositories
                        .entry((row.primary.path.as_path(), row.title.as_str()))
                        .or_insert_with(Vec::new)
                        .push((entity, row.confidence));
                } else if row.kind == Kind::ResultMap {
                    results
                        .entry(site_key(&row.primary))
                        .or_insert_with(Vec::new)
                        .push((entity, row.confidence));
                } else if row.kind == Kind::Mapper
                    && let Some(statement) = index.enclosing_statement(&row.primary)
                    && let Some(owner) = rows.get(statement).filter(|owner| visible(owner))
                {
                    links.insert((entity, statement), row.confidence.max(owner.confidence));
                }
            }
        }

        // Derived method targets are field locations. Join the resolver's
        // qualified method owner to a repository in that same declaration file.
        // XML statement targets instead point to Java mapper methods. Follow
        // exact resultMap reference ranges, never a table-name or SQL substring.
        for (id, row) in rows.iter().enumerate() {
            if links.len() >= super::MAX_ROWS {
                batch.reasons.insert("row_limit");
                break;
            }
            if row.kind == Kind::Derived
                && visible(row)
                && let Some((owner, _)) = row.title.rsplit_once('.')
                && let Some(domains) = repositories.get(&(row.primary.path.as_path(), owner))
            {
                for &(entity, evidence) in domains {
                    links.insert((entity, id), evidence.max(row.confidence));
                }
            } else if row.kind == Kind::ResultMap
                && visible(row)
                && let Some(statement) = index.enclosing_statement(&row.primary)
                && let Some(owner) = rows.get(statement).filter(|owner| visible(owner))
            {
                for target in &row.targets {
                    if let Some(domains) = results.get(&site_key(target)) {
                        for &(entity, evidence) in domains {
                            links.insert(
                                (entity, statement),
                                evidence.max(row.confidence).max(owner.confidence),
                            );
                        }
                    }
                }
            }
        }

        let hits = self.position.map(|position| {
            index
                .at(self.path, position)
                .into_iter()
                .collect::<BTreeSet<_>>()
        });
        let anchored = |id: usize| {
            hits.as_ref().map_or_else(
                || {
                    rows.get(id)
                        .is_some_and(|row| row.primary.path == self.path)
                },
                |hits| hits.contains(&id),
            )
        };
        let mut selected = declarations
            .iter()
            .copied()
            .filter(|&id| anchored(id))
            .collect::<BTreeSet<_>>();
        if selected.is_empty() {
            if self.position.is_none() && self.name.is_some() {
                selected = declarations;
            } else {
                selected.extend(
                    links
                        .keys()
                        .filter_map(|&(entity, id)| anchored(id).then_some(entity)),
                );
            }
        }
        if selected.is_empty() && !mapped {
            batch.reasons.insert("orm_entity_unavailable");
        } else if self.name.is_some() && selected.len() > 1 {
            batch.reasons.insert("orm_entity_ambiguous");
        }
        for id in &selected {
            if let Some(row) = rows.get(*id)
                && !mapping_fact(row, row, row.confidence, batch)
            {
                return;
            }
        }
        for ((entity, id), confidence) in links {
            if selected.contains(&entity)
                && let (Some(entity), Some(row)) = (rows.get(entity), rows.get(id))
                && !mapping_fact(row, entity, confidence, batch)
            {
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::spring::configuration::{Binding, Source};

    fn select<'a>(path: &'a Path, name: Option<&'a str>) -> Selection<'a> {
        Selection {
            path,
            name,
            position: None,
            allows: &|_| true,
            allows_module: &|_| true,
        }
    }

    #[test]
    fn configuration_with_a_private_consumer_does_not_export_shared_sources() {
        let index = Index::Configuration(ConfigurationIndex::synthetic(2));
        let selection = Selection {
            allows_module: &|name| name != "application",
            ..select(Path::new("/sample"), None)
        };
        for operation in [Operation::Configuration, Operation::PropertyUsages] {
            let batch = index.project(&selection, operation);
            assert!(batch.rows.is_empty());
            assert!(batch.reasons.contains("framework_source_filtered"));
        }
    }

    fn has_detail(row: &Fact, key: &str, value: &str) -> bool {
        row.detail.get(key).is_some_and(|field| field == value)
    }

    #[test]
    fn framework_navigation_preserves_co_located_beans_and_route_origins() {
        let mut graph = BeanGraph::synthetic(2);
        let graph = Arc::get_mut(&mut graph).expect("exclusive graph");
        let beans = &mut Arc::get_mut(&mut graph.index)
            .expect("exclusive beans")
            .beans;
        let source = beans.first().expect("source").location.clone();
        beans.get_mut(1).expect("other").location = source.clone();
        let graph = Index::Graph(Arc::new(BeanGraph::build(
            graph.index.clone(),
            &Default::default(),
        )));
        let selected = Selection {
            position: Some(source.range.start),
            ..select(&source.path, None)
        };
        let rows = graph.project(&selected, Operation::Beans);
        assert_eq!(rows.rows.len(), 2);
        assert!(rows.reasons.contains("bean_ambiguous"));
        assert!(rows.rows.iter().all(|row| row.confidence == "candidate"));

        let mut endpoints = EndpointIndex::synthetic(1);
        let index = Arc::get_mut(&mut endpoints).expect("exclusive endpoints");
        let route = index.endpoints.first_mut().expect("route");
        route.controller_location.range = Range::new(Position::new(4, 0), Position::new(4, 10));
        route.mapping.range = Range::new(Position::new(6, 0), Position::new(6, 10));
        route.path = "/${lookup}/redacted".into();
        let mapping = route.mapping.clone();
        let controller = route.controller_location.clone();
        let handler = route.location.clone();
        index.reindex_test_locations();
        let index = Index::Endpoints(endpoints);
        for anchor in [&mapping, &controller, &handler] {
            let query = Selection {
                position: Some(anchor.range.start),
                ..select(&anchor.path, None)
            };
            let result = index.project(&query, Operation::Endpoints);
            assert!(result.rows.iter().any(|row| row.kind == "controller"
                && row.range == Some(controller.range)
                && row.related.as_ref().map(|(_, range)| *range) == Some(handler.range)));
            assert!(result.rows.iter().any(|row| row.kind == "endpoint"
                && row.confidence == "unknown"
                && !row.detail.contains_key("route")));
            assert!(result.reasons.contains("endpoint_route_filtered"));
        }
    }

    #[test]
    fn framework_navigation_links_properties_and_java_without_values() {
        let index = Index::Configuration(ConfigurationIndex::synthetic(2));
        for (operation, path, counterpart) in [
            (
                Operation::Configuration,
                "/sample/application.yml",
                "/sample/ClientProperties.java",
            ),
            (
                Operation::PropertyUsages,
                "/sample/ClientProperties.java",
                "/sample/application.yml",
            ),
        ] {
            let query = Selection {
                position: Some(Position::new(1, 1)),
                ..select(Path::new(path), None)
            };
            let result = index.project(&query, operation);
            assert!(result.rows.iter().any(|row| row.name == "sample.item-1"
                && row.path == Path::new(path)
                && row.related.as_ref().is_some_and(|(path, range)| path
                    == Path::new(counterpart)
                    && range.start.line == 1)));
            assert!(
                result
                    .rows
                    .iter()
                    .all(|row| !row.detail.contains_key("value"))
            );
        }
    }

    #[test]
    fn injection_selection_preserves_alternatives_and_excludes_private_definitions() {
        let mut graph = BeanGraph::synthetic(3);
        let data = Arc::get_mut(&mut graph).expect("exclusive graph");
        for edge in data.edges.iter_mut().take(2) {
            edge.injection = 0;
            edge.reason = Reason::Multiple;
            edge.confidence = Confidence::Possible;
        }
        let owner = data
            .index
            .beans
            .first()
            .expect("consumer")
            .location
            .path
            .clone();
        let private = data
            .index
            .beans
            .get(2)
            .expect("candidate")
            .location
            .path
            .clone();
        let selection = Selection {
            position: Some(Position::new(8, 4)),
            ..select(&owner, Some("bean00001"))
        };
        let index = Index::Graph(graph);
        let batch = index.project(&selection, Operation::Injections);
        assert_eq!(batch.rows.len(), 2);
        assert!(batch.reasons.contains("bean_ambiguous"));
        assert!(batch.rows.iter().all(|row| {
            row.confidence == "candidate"
                && row.path == owner
                && row.related.is_some()
                && has_detail(row, "reason", "multiple")
        }));
        let public = Selection {
            allows: &|path| path != private,
            ..selection
        };
        let batch = index.project(&public, Operation::Injections);
        assert!(batch.reasons.contains("framework_source_filtered"));
        assert_eq!(batch.rows.len(), 1);
        assert!(
            batch
                .rows
                .iter()
                .all(|row| has_detail(row, "to", "bean00001"))
        );
        let named = select(
            owner.parent().expect("fixture root"),
            Some("sample.Service00001"),
        );
        let batch = index.project(&named, Operation::Beans);
        assert_eq!(batch.rows.len(), 1);
        assert!(batch.rows.iter().any(|row| row.name == "bean00001"));
        let batch = index.project(&named, Operation::BeanGraph);
        assert!(batch.rows.iter().any(|row| row.kind == "injection"));
    }

    #[test]
    fn endpoint_uses_exact_semantic_keys_and_only_exports_a_route_template() {
        let mut endpoints = EndpointIndex::synthetic(13);
        let endpoint = Arc::get_mut(&mut endpoints)
            .and_then(|index| index.endpoints.iter_mut().find(|row| row.method == "item0"))
            .expect("test endpoint");
        endpoint.headers.push("X-Test=hiddenHeader".into());
        endpoint.params.push("probe=hiddenParameter".into());
        endpoint.version = Some("hiddenVersion".into());
        endpoint.methods.push("HEAD".into());
        let index = Index::Endpoints(endpoints);
        let selection = select(
            Path::new("/sample"),
            Some("ItemController GET /api/items/0"),
        );
        let batch = index.project(&selection, Operation::Endpoints);
        assert_eq!(batch.rows.len(), 1);
        let row = batch.rows.first().expect("GET endpoint");
        assert!(has_detail(row, "http", "GET") && has_detail(row, "route", "/api/items/0"));
        assert!(row.detail.values().all(|value| !value.contains("hidden")));
        let exact = select(Path::new("/sample"), Some("/api/items/1"));
        let batch = index.project(&exact, Operation::Endpoints);
        assert_eq!(batch.rows.len(), 1);
        assert!(route_template("/v2/items/{id}/summary"));
        for invalid in [
            "/private?query=hidden",
            "/../file",
            "/${lookup}",
            "//user@host",
            "/{id:.*}",
        ] {
            assert!(!route_template(invalid));
        }
    }

    #[test]
    fn settings_resolve_by_key_and_bind_across_modules_without_metadata_or_values() {
        let index = ConfigurationIndex::synthetic(3);
        let mut settings = index
            .compare("application", "", "", "")
            .expect("default view");
        let setting = settings
            .iter_mut()
            .find(|setting| setting.key == "sample.item-1")
            .expect("key");
        setting.default_value = Some("hiddenDefault".into());
        setting.description = Some("hiddenDescription".into());
        let location = Location {
            path: "/sample/library/Settings.java".into(),
            range: Range::new(Position::new(2, 4), Position::new(2, 10)),
        };
        setting.bindings.push(Binding {
            kind: BindingKind::Value,
            ty: Some("hiddenBinding".into()),
            location: location.clone(),
        });
        let source = setting.before.first_mut().expect("definition");
        let source_location = source.location.clone();
        *source = Source {
            name: "hiddenSource".into(),
            path_label: "hiddenLabel".into(),
            profile: Some("hiddenProfile".into()),
            document: 1,
            location: source_location.clone(),
        };
        let selection = select(Path::new("/sample"), Some("sample.item1"));
        let mut batch = Batch::default();
        assert!(selection.setting(
            setting,
            "application",
            Operation::PropertyUsages,
            &mut batch
        ));
        assert_eq!(batch.rows.len(), 2);
        assert!(
            batch
                .rows
                .iter()
                .any(|row| row.path == location.path && has_detail(row, "binding", "value"))
        );
        assert!(batch.rows.iter().all(|row| {
            row.related
                == source_location
                    .as_ref()
                    .map(|source| (source.path.clone(), source.range))
                && row.detail.values().all(|value| !value.contains("hidden"))
        }));
        let restricted = Selection {
            allows: &|path| !path.ends_with("application.yml"),
            ..selection
        };
        let mut batch = Batch::default();
        assert!(restricted.setting(
            setting,
            "application",
            Operation::PropertyUsages,
            &mut batch
        ));
        assert!(batch.rows.is_empty() && batch.reasons.contains("framework_source_filtered"));
        setting.key = "service.credentials.password".into();
        assert!(restricted.setting(setting, "application", Operation::Configuration, &mut batch));
        assert!(batch.rows.is_empty() && batch.reasons.contains("configuration_key_filtered"));
        let index = Index::Configuration(index);
        let definitions = index.project(&selection, Operation::Configuration);
        let usages = index.project(&selection, Operation::PropertyUsages);
        assert_eq!(definitions.rows.len(), 1);
        assert_eq!(usages.rows.len(), 1);
    }

    fn site(path: &str, line: u32) -> Site {
        Site {
            path: path.into(),
            range: Range::new(Position::new(line, 0), Position::new(line, 8)),
            module: "sample".into(),
        }
    }

    fn mapping(kind: Kind, title: &str, primary: Site, targets: Vec<Site>) -> Row {
        Row {
            kind,
            title: title.into(),
            detail: "untrusted report".into(),
            sql: Some("statement text must stay local".into()),
            confidence: MappingConfidence::Confirmed,
            primary,
            targets,
            table: None,
        }
    }

    #[test]
    fn framework_navigation_follows_mapper_positions_and_keeps_table_scopes_separate() {
        let xml = site("/store/Order.xml", 4);
        let first = site("/store/OrderMapper.java", 7);
        let second = site("/store/OrderMapper.java", 10);
        let mut statement = mapping(
            Kind::Statement,
            "store.OrderMapper.find",
            xml.clone(),
            vec![first.clone(), second.clone()],
        );
        statement.confidence = MappingConfidence::Ambiguous;
        statement.table = Some(java_orm::Table {
            name: "orders".into(),
            schema: Some("shop".into()),
            catalog: None,
            column: None,
            explicit: true,
        });
        let mut unrelated = mapping(
            Kind::Statement,
            "billing.Mapper.other",
            site("/billing/Order.xml", 3),
            vec![site("/billing/Mapper.java", 2)],
        );
        unrelated.table = Some(java_orm::Table {
            name: "orders".into(),
            schema: Some("billing".into()),
            catalog: None,
            column: None,
            explicit: true,
        });
        let mut dynamic = mapping(
            Kind::Statement,
            "store.OrderMapper.dynamic",
            site("/store/Order.xml", 11),
            vec![site("/store/OrderMapper.java", 13)],
        );
        dynamic.confidence = MappingConfidence::Inferred;
        let index = Index::Persistence(OrmIndex::synthetic(vec![statement, unrelated, dynamic]));
        for anchor in [&xml, &first, &second] {
            let selected = Selection {
                position: Some(anchor.range.start),
                ..select(&anchor.path, None)
            };
            let result = index.project(&selected, Operation::EntityImpact);
            let links = result
                .rows
                .iter()
                .filter(|row| row.kind == "mapper_statement")
                .collect::<Vec<_>>();
            assert_eq!(links.len(), 2);
            assert!(
                links
                    .iter()
                    .all(|row| row.path == xml.path && row.confidence == "candidate")
            );
            assert!(
                links
                    .iter()
                    .any(|row| row.related == Some((first.path.clone(), first.range)))
            );
            assert!(
                links
                    .iter()
                    .any(|row| row.related == Some((second.path.clone(), second.range)))
            );
            assert!(
                result
                    .rows
                    .iter()
                    .any(|row| row.kind == "mapped_table" && row.name == "shop.orders")
            );
            assert!(
                !result
                    .rows
                    .iter()
                    .any(|row| row.path.starts_with("/billing"))
            );
        }
        let lookup = select(&xml.path, Some("shop.orders"));
        let result = index.project(&lookup, Operation::EntityImpact);
        assert!(
            result
                .rows
                .iter()
                .any(|row| row.kind == "mapper_statement" && row.path == xml.path)
        );
        assert!(result.rows.iter().all(|row| {
            row.path == xml.path
                && row
                    .detail
                    .values()
                    .all(|value| !value.contains("statement text"))
        }));
        let matches = index.project(&select(&xml.path, Some("orders")), Operation::EntityImpact);
        assert!(matches.reasons.contains("orm_table_ambiguous"));
        let hidden = Selection {
            allows: &|path| path != first.path,
            ..lookup
        };
        assert!(
            index
                .project(&hidden, Operation::EntityImpact)
                .rows
                .is_empty()
        );
        let dynamic = Selection {
            position: Some(Position::new(11, 1)),
            ..select(&xml.path, None)
        };
        let result = index.project(&dynamic, Operation::EntityImpact);
        assert!(result.reasons.contains("orm_table_unresolved"));
        assert!(result.rows.iter().all(|row| row.kind != "mapped_table"));
    }

    #[test]
    fn entity_impact_joins_locations_not_same_name_or_sql_text() {
        let customer = site("/domain/Customer.java", 1);
        let shadow = site("/shadow/Customer.java", 1);
        let repository = "/storage/CustomerRepository.java";
        let mut domain = mapping(Kind::Entity, "Customer", customer.clone(), vec![]);
        domain.detail = "domain.Customer".into();
        let mut unrelated = mapping(Kind::Entity, "Customer", shadow.clone(), vec![]);
        unrelated.detail = "shadow.Customer".into();
        let index = Index::Persistence(OrmIndex::synthetic(vec![
            domain,
            unrelated,
            mapping(
                Kind::Repository,
                "storage.CustomerRepository",
                site(repository, 2),
                vec![customer.clone()],
            ),
            mapping(
                Kind::Derived,
                "storage.CustomerRepository.findByLogin",
                site(repository, 3),
                vec![site("/domain/Customer.java", 5)],
            ),
            mapping(
                Kind::Jpql,
                "storage.CustomerRepository.byLogin",
                site(repository, 4),
                vec![customer.clone()],
            ),
            mapping(
                Kind::Native,
                "storage.CustomerRepository.nativeLogin",
                site(repository, 5),
                vec![customer.clone()],
            ),
            mapping(
                Kind::Statement,
                "shadow.CustomerMapper.findOne",
                site("/shadow/CustomerMapper.java", 6),
                vec![shadow],
            ),
            mapping(
                Kind::Statement,
                "storage.CustomerMapper.update",
                site("/storage/CustomerMapper.java", 6),
                vec![customer.clone()],
            ),
            mapping(
                Kind::Native,
                "statement text must stay local",
                site(repository, 7),
                vec![customer.clone()],
            ),
        ]));
        let selected = select(&customer.path, Some("domain.Customer"));
        let batch = index.project(&selected, Operation::EntityImpact);
        let kinds = batch
            .rows
            .iter()
            .map(|row| row.kind)
            .collect::<BTreeSet<_>>();
        assert_eq!(
            kinds,
            BTreeSet::from([
                "entity",
                "repository",
                "derived_query",
                "jpql",
                "native_sql",
                "statement"
            ])
        );
        assert!(batch.reasons.contains("unsupported_identifier"));
        assert!(batch.rows.iter().all(|row| !row.name.contains("shadow")
            && !row.name.contains(' ')
            && row.detail.values().all(|v| !v.contains(' '))
            && (row.kind == "entity"
                || row.related == Some((customer.path.clone(), customer.range)))));
        let restricted = Selection {
            allows: &|path| path != Path::new(repository),
            ..selected
        };
        let batch = index.project(&restricted, Operation::EntityImpact);
        assert!(batch.reasons.contains("framework_source_filtered"));
        assert!(
            batch
                .rows
                .iter()
                .all(|row| row.path != Path::new(repository))
        );
        let bait = select(&customer.path, Some("statement text"));
        assert!(
            index
                .project(&bait, Operation::EntityImpact)
                .rows
                .is_empty()
        );
    }
}
