mod conditions;
pub(super) use conditions::{matches_profiles, sensitive_key};
mod sites;

pub use conditions::{Availability, Condition, Scenario};
pub(super) use sites::{SiteCache, visible_source};

use super::beans::{Bean, BeanIndex, Injection, Location};
use crate::{Project, WorktreeId};
use anyhow::{Context as _, Result, ensure};
use gpui::{App, AppContext as _, Context, Task};
use lsp::{Position, Range};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::Arc,
};

const FACTORY: &str = "org.springframework.beans.factory.FactoryBean";
const MAX_CANDIDATES: usize = 1024;
const MAX_EDGES: usize = 250_000;
const MAX_CHECKS: usize = 1_000_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Origin {
    Component,
    Configuration,
    FactoryMethod,
    FactoryBean,
    AutoConfiguration,
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InjectionKind {
    Constructor,
    Field,
    Method,
    FactoryMethod,
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Filter {
    All,
    Cycles,
    Uncertain,
    Factories,
    Conditional,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Confidence {
    Strong,
    Possible,
    Unknown,
    Excluded,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reason {
    Unique,
    Qualifier,
    Primary,
    Name,
    Multiple,
    Alternative,
    Conditional,
    FactoryProduct,
    Missing,
    Collection,
    Deferred,
    Unsupported,
    Inactive,
    SelfReference,
    Limit,
}

pub struct BeanNode {
    pub origin: Origin,
    pub availability: Availability,
    pub conditions: Vec<Condition>,
    pub configuration: Option<usize>,
    pub cycle: Option<usize>,
}

pub struct Edge {
    pub from: usize,
    pub to: Option<usize>,
    pub injection: usize,
    pub confidence: Confidence,
    pub reason: Reason,
    pub cycle: bool,
}

pub struct Cycle {
    pub members: Vec<usize>,
    pub possible: bool,
}

struct Hit {
    range: Range,
    bean: usize,
}

/// Node and edge indices are valid only for this index and condition scenario.
/// An edge points from the consumer to a candidate, never to a live container object.
pub struct BeanGraph {
    pub index: Arc<BeanIndex>,
    pub nodes: Vec<BeanNode>,
    pub edges: Vec<Edge>,
    pub cycles: Vec<Cycle>,
    pub truncated: bool,
    inputs: Vec<Vec<usize>>,
    outputs: Vec<Vec<usize>>,
    locations: BTreeMap<PathBuf, Vec<Hit>>,
    search_terms: Vec<String>,
}

fn argument<'a>(ty: &'a str, wrapper: &str) -> Option<&'a str> {
    ty.strip_prefix(wrapper)?
        .strip_prefix('<')?
        .strip_suffix('>')
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn factory(bean: &Bean) -> Option<&str> {
    std::iter::once(&bean.ty)
        .chain(&bean.supertypes)
        .find_map(|ty| (ty == FACTORY || argument(ty, FACTORY).is_some()).then_some(ty.as_str()))
}

fn origin(bean: &Bean) -> Origin {
    if factory(bean).is_some() {
        Origin::FactoryBean
    } else if bean.factory {
        Origin::FactoryMethod
    } else if bean.auto_configuration {
        Origin::AutoConfiguration
    } else if bean.configuration {
        Origin::Configuration
    } else if bean.annotations.iter().any(|a| {
        matches!(
            a.ty.as_str(),
            "org.springframework.stereotype.Component"
                | "org.springframework.stereotype.Service"
                | "org.springframework.stereotype.Repository"
                | "org.springframework.stereotype.Controller"
                | "org.springframework.web.bind.annotation.RestController"
                | "jakarta.inject.Named"
                | "javax.inject.Named"
        )
    }) {
        Origin::Component
    } else {
        Origin::Unknown
    }
}

#[derive(Default)]
struct Mode {
    multiple: bool,
    deferred: bool,
    uncertain: bool,
}

fn target(point: &Injection) -> Option<(&str, Mode)> {
    let mut ty = point.ty.as_str();
    let mut mode = Mode::default();
    for annotation in &point.annotations {
        if annotation.ty == "org.springframework.context.annotation.Lazy"
            && !annotation
                .attributes
                .get("value")
                .is_some_and(|v| v.iter().any(|v| v.name == "false"))
        {
            mode.deferred = true;
        }
        if annotation.ty == "org.springframework.beans.factory.annotation.Qualifier"
            && (annotation.meta || point.qualifiers.is_empty())
        {
            mode.uncertain = true;
        }
    }
    for _ in 0..4 {
        if let Some(element) = ty.strip_suffix("[]") {
            mode.multiple = true;
            ty = element;
        } else if let Some(element) = ["java.util.List", "java.util.Collection", "java.util.Set"]
            .into_iter()
            .find_map(|kind| argument(ty, kind))
        {
            mode.multiple = true;
            ty = element;
        } else if let Some(map) = argument(ty, "java.util.Map") {
            let ("java.lang.String", element) = map.split_once(',')? else {
                return None;
            };
            mode.multiple = true;
            ty = element.trim();
        } else if let Some(element) = [
            "javax.inject.Provider",
            "jakarta.inject.Provider",
            "org.springframework.beans.factory.ObjectFactory",
            "org.springframework.beans.factory.ObjectProvider",
        ]
        .into_iter()
        .find_map(|kind| argument(ty, kind))
        {
            mode.deferred = true;
            ty = element;
        } else if let Some(element) = argument(ty, "java.util.Optional") {
            ty = element;
        } else {
            break;
        }
    }
    if ty.is_empty() || ty == "java.lang.Object" || ty.contains(['?', '[', ']']) {
        return None;
    }
    if ty.contains('<') {
        mode.uncertain = true;
    }
    Some((ty, mode))
}

fn same_name(bean: &Bean, name: &str) -> bool {
    bean.name == name || bean.aliases.iter().any(|alias| alias == name)
}

fn locate(locations: &mut BTreeMap<PathBuf, Vec<Hit>>, id: usize, location: &Location) {
    locations
        .entry(location.path.clone())
        .or_default()
        .push(Hit {
            range: location.range,
            bean: id,
        });
}

fn location_key(location: &Location) -> (&Path, Position, Position) {
    (&location.path, location.range.start, location.range.end)
}

impl BeanGraph {
    pub fn build(index: Arc<BeanIndex>, scenario: &Scenario) -> Self {
        let count = index.beans.len();
        let mut nodes = Vec::with_capacity(count);
        let mut locations = BTreeMap::new();
        let mut search_terms = Vec::with_capacity(count);
        let mut products = BTreeMap::<&str, Vec<usize>>::new();
        let mut declarations = BTreeMap::new();
        for (id, bean) in index.beans.iter().enumerate() {
            if !bean.factory {
                declarations
                    .entry(location_key(&bean.location))
                    .and_modify(|v| *v = None)
                    .or_insert(Some(id));
            }
            if let Some(ty) = factory(bean).and_then(|ty| argument(ty, FACTORY))
                && ty != "java.lang.Object"
                && !ty.contains('?')
            {
                products.entry(ty).or_default().push(id);
            }
            let conditions = conditions::evaluate(bean, scenario);
            nodes.push(BeanNode {
                origin: origin(bean),
                availability: conditions::availability(&conditions),
                conditions,
                configuration: None,
                cycle: None,
            });
            locate(&mut locations, id, &bean.location);
            for annotation in &bean.annotations {
                if let Some(location) = &annotation.location {
                    locate(&mut locations, id, location);
                }
            }
            for point in &bean.injections {
                locate(&mut locations, id, &point.location);
                for annotation in &point.annotations {
                    if let Some(location) = &annotation.location {
                        locate(&mut locations, id, location);
                    }
                }
            }
            let mut terms = vec![bean.name.as_str(), &bean.ty, &bean.module];
            terms.extend(
                bean.aliases
                    .iter()
                    .chain(&bean.qualifiers)
                    .chain(&bean.supertypes)
                    .chain(&bean.profiles)
                    .map(String::as_str),
            );
            terms.extend(
                bean.injections
                    .iter()
                    .flat_map(|point| [point.name.as_str(), point.ty.as_str()]),
            );
            search_terms.push(terms.join(" ").to_lowercase());
        }
        for (id, bean) in index.beans.iter().enumerate() {
            if let Some(parent) = bean
                .declared_by
                .as_ref()
                .and_then(|location| declarations.get(&location_key(location)))
                .copied()
                .flatten()
            {
                let inherited = nodes
                    .get(parent)
                    .map(|node| node.conditions.clone())
                    .unwrap_or_default();
                if let Some(node) = nodes.get_mut(id) {
                    node.configuration = Some(parent);
                    node.conditions.extend(inherited);
                    node.availability = conditions::availability(&node.conditions);
                }
            }
        }
        let mut graph = Self {
            index: index.clone(),
            nodes,
            locations,
            search_terms,
            edges: Vec::new(),
            cycles: Vec::new(),
            truncated: false,
            inputs: vec![Vec::new(); count],
            outputs: vec![Vec::new(); count],
        };
        let mut budget = MAX_CHECKS;
        'sources: for (from, bean) in index.beans.iter().enumerate() {
            for (injection, point) in bean.injections.iter().enumerate() {
                if point.value {
                    continue;
                }
                if graph.edges.len() >= MAX_EDGES {
                    graph.truncated = true;
                    break 'sources;
                }
                let Some((ty, mode)) = target(point) else {
                    graph.push(
                        from,
                        injection,
                        None,
                        Confidence::Unknown,
                        Reason::Unsupported,
                    );
                    continue;
                };
                let matches = index.definition_ids(ty);
                let possible_products = products.get(ty).map(Vec::as_slice).unwrap_or_default();
                let checks = matches.len() + possible_products.len();
                if checks > budget
                    || checks > MAX_CANDIDATES
                    || graph.edges.len() + checks > MAX_EDGES
                {
                    graph.truncated = true;
                    graph.push(from, injection, None, Confidence::Unknown, Reason::Limit);
                    continue;
                }
                budget -= checks;
                let eligible = |id: &&usize| {
                    index
                        .beans
                        .get(**id)
                        .is_some_and(|candidate| index.eligible(point, candidate))
                };
                let targets = matches.iter().filter(eligible).copied().collect::<Vec<_>>();
                let product_ids = possible_products
                    .iter()
                    .filter(eligible)
                    .copied()
                    .collect::<Vec<_>>();
                graph.connect(from, injection, point, mode, &targets, &product_ids);
            }
        }
        graph.detect_cycles();
        graph
    }

    fn push(
        &mut self,
        from: usize,
        injection: usize,
        to: Option<usize>,
        confidence: Confidence,
        reason: Reason,
    ) {
        let id = self.edges.len();
        self.edges.push(Edge {
            from,
            to,
            injection,
            confidence,
            reason,
            cycle: false,
        });
        if let Some(outgoing) = self.outputs.get_mut(from) {
            outgoing.push(id);
        }
        if let Some(incoming) = to.and_then(|to| self.inputs.get_mut(to)) {
            incoming.push(id);
        }
    }

    fn self_reference(&self, from: usize, id: usize) -> bool {
        from == id
            || self
                .nodes
                .get(id)
                .is_some_and(|node| node.configuration == Some(from))
    }

    fn connect(
        &mut self,
        from: usize,
        injection: usize,
        point: &Injection,
        mode: Mode,
        targets: &[usize],
        products: &[usize],
    ) {
        let Some(owner) = self.nodes.get(from) else {
            return;
        };
        let owner_state = owner.availability;
        let owner_configuration = owner.configuration;
        let active = targets
            .iter()
            .copied()
            .filter(|&id| {
                !self.self_reference(from, id)
                    && self
                        .nodes
                        .get(id)
                        .is_some_and(|node| node.availability != Availability::Excluded)
            })
            .collect::<Vec<_>>();
        let primary = active
            .iter()
            .filter(|&&id| self.index.beans.get(id).is_some_and(|bean| bean.primary))
            .copied()
            .collect::<Vec<_>>();
        let named = active
            .iter()
            .filter(|&&id| {
                self.index
                    .beans
                    .get(id)
                    .is_some_and(|bean| same_name(bean, &point.name))
            })
            .copied()
            .collect::<Vec<_>>();
        let choice = match (active.as_slice(), primary.as_slice(), named.as_slice()) {
            ([id], _, _) => Some((
                *id,
                if point.qualifiers.is_empty() {
                    Reason::Unique
                } else {
                    Reason::Qualifier
                },
            )),
            (_, [id], _) => Some((*id, Reason::Primary)),
            (_, [], [id]) => Some((*id, Reason::Name)),
            _ => None,
        };
        let inactive = owner_state == Availability::Excluded;
        let uncertain = owner_state == Availability::Unknown
            || !products.is_empty()
            || !self
                .index
                .beans
                .get(from)
                .is_some_and(|bean| !bean.factory || owner_configuration.is_some());
        if targets.is_empty() && products.is_empty() {
            let reason = if inactive {
                Reason::Inactive
            } else if mode.uncertain {
                Reason::Unsupported
            } else {
                Reason::Missing
            };
            self.push(
                from,
                injection,
                None,
                if inactive {
                    Confidence::Excluded
                } else {
                    Confidence::Unknown
                },
                reason,
            );
            return;
        }
        for &id in targets.iter().chain(products) {
            let Some(node) = self.nodes.get(id) else {
                continue;
            };
            let (confidence, reason) = if inactive || node.availability == Availability::Excluded {
                (Confidence::Excluded, Reason::Inactive)
            } else if node.origin == Origin::FactoryBean {
                (Confidence::Unknown, Reason::FactoryProduct)
            } else if mode.deferred {
                (Confidence::Possible, Reason::Deferred)
            } else if self.self_reference(from, id) {
                (
                    if active.is_empty() {
                        Confidence::Possible
                    } else {
                        Confidence::Excluded
                    },
                    Reason::SelfReference,
                )
            } else if mode.uncertain {
                (Confidence::Unknown, Reason::Unsupported)
            } else if mode.multiple {
                (
                    if node.availability == Availability::Unknown || uncertain {
                        Confidence::Possible
                    } else {
                        Confidence::Strong
                    },
                    Reason::Collection,
                )
            } else if let Some((selected, reason)) = choice {
                if selected == id {
                    if uncertain || node.availability == Availability::Unknown {
                        (Confidence::Possible, Reason::Conditional)
                    } else if reason == Reason::Name {
                        (Confidence::Possible, reason)
                    } else {
                        (Confidence::Strong, reason)
                    }
                } else {
                    (Confidence::Possible, Reason::Alternative)
                }
            } else if node.availability == Availability::Unknown {
                (Confidence::Possible, Reason::Conditional)
            } else {
                (Confidence::Possible, Reason::Multiple)
            };
            self.push(from, injection, Some(id), confidence, reason);
        }
    }

    pub fn outgoing(&self, node: usize) -> &[usize] {
        self.outputs
            .get(node)
            .map(Vec::as_slice)
            .unwrap_or_default()
    }
    pub fn incoming(&self, node: usize) -> &[usize] {
        self.inputs.get(node).map(Vec::as_slice).unwrap_or_default()
    }

    pub(super) fn beans_at(&self, path: &Path, position: Position) -> impl Iterator<Item = usize> {
        let mut hits = self
            .locations
            .get(path)
            .into_iter()
            .flatten()
            .filter_map(move |item| {
                (item.range.start == position
                    || (item.range.start..item.range.end).contains(&position))
                .then_some(item.bean)
            });
        let first = hits.next().or_else(|| self.factory_at(path, position));
        first.into_iter().chain(hits)
    }

    pub fn at(&self, path: &Path, position: Position) -> Option<usize> {
        let mut hits = self.beans_at(path, position);
        let first = hits.next()?;
        if hits.all(|hit| hit == first) {
            Some(first)
        } else {
            None
        }
    }

    pub fn search(&self, query: &str, filter: Filter) -> Vec<usize> {
        let query = query.to_lowercase();
        let tokens = query.split_whitespace().take(32).collect::<Vec<_>>();
        self.nodes
            .iter()
            .enumerate()
            .filter_map(|(id, node)| {
                let included = match filter {
                    Filter::All => true,
                    Filter::Cycles => node.cycle.is_some(),
                    Filter::Factories => {
                        matches!(node.origin, Origin::FactoryBean | Origin::FactoryMethod)
                    }
                    Filter::Conditional => !node.conditions.is_empty(),
                    Filter::Uncertain => {
                        node.availability == Availability::Unknown
                            || node.origin == Origin::FactoryBean
                            || self.outgoing(id).iter().any(|&edge| {
                                self.edges.get(edge).is_some_and(|edge| {
                                    matches!(
                                        edge.confidence,
                                        Confidence::Unknown | Confidence::Possible
                                    )
                                })
                            })
                    }
                };
                (included
                    && tokens.iter().all(|token| {
                        self.search_terms
                            .get(id)
                            .is_some_and(|terms| terms.contains(token))
                    }))
                .then_some(id)
            })
            .collect()
    }
}

impl Edge {
    fn participates(&self, include_possible: bool) -> bool {
        self.to.is_some()
            && (self.confidence == Confidence::Strong
                || (include_possible
                    && self.confidence == Confidence::Possible
                    && self.reason != Reason::Deferred))
    }
}

impl BeanGraph {
    // Iterative Kosaraju keeps a long chain of generated beans off the stack.
    // Do not let one ambiguous link downgrade a smaller strong component.
    fn detect_cycles(&mut self) {
        for include_possible in [false, true] {
            let mut visited = vec![false; self.nodes.len()];
            let mut order = Vec::with_capacity(self.nodes.len());
            for start in 0..self.nodes.len() {
                if visited[start] {
                    continue;
                }
                let mut stack = vec![(start, 0usize)];
                visited[start] = true;
                while let Some((current, next)) = stack.last_mut() {
                    if let Some(&edge) = self.outgoing(*current).get(*next) {
                        *next += 1;
                        let Some(to) = self
                            .edges
                            .get(edge)
                            .filter(|edge| edge.participates(include_possible))
                            .and_then(|edge| edge.to)
                        else {
                            continue;
                        };
                        if let Some(seen) = visited.get_mut(to)
                            && !*seen
                        {
                            *seen = true;
                            stack.push((to, 0));
                        }
                    } else {
                        order.push(*current);
                        stack.pop();
                    }
                }
            }
            let mut components = vec![usize::MAX; self.nodes.len()];
            for start in order.into_iter().rev() {
                if components[start] != usize::MAX {
                    continue;
                }
                let mut stack = vec![start];
                let mut members = Vec::new();
                components[start] = start;
                while let Some(current) = stack.pop() {
                    members.push(current);
                    for &id in self.incoming(current) {
                        if let Some(edge) = self
                            .edges
                            .get(id)
                            .filter(|edge| edge.participates(include_possible))
                            && let Some(component) = components.get_mut(edge.from)
                            && *component == usize::MAX
                        {
                            *component = start;
                            stack.push(edge.from);
                        }
                    }
                }
                if members.len() == 1
                    && !self.outgoing(start).iter().any(|&id| {
                        self.edges.get(id).is_some_and(|edge| {
                            edge.to == Some(start) && edge.participates(include_possible)
                        })
                    })
                {
                    continue;
                }
                if include_possible
                    && self
                        .nodes
                        .get(start)
                        .and_then(|node| node.cycle)
                        .and_then(|id| self.cycles.get(id))
                        .is_some_and(|existing| existing.members.len() == members.len())
                {
                    continue;
                }
                members.sort_unstable();
                let id = self.cycles.len();
                for &member in &members {
                    if let Some(node) = self.nodes.get_mut(member) {
                        node.cycle.get_or_insert(id);
                    }
                }
                self.cycles.push(Cycle {
                    members,
                    possible: include_possible,
                });
            }
            for edge in &mut self.edges {
                if let Some(to) = edge.to
                    && edge.participates(include_possible)
                    && components.get(edge.from) == components.get(to)
                {
                    edge.cycle = true;
                }
            }
        }
    }
}

impl Project {
    pub(super) fn current_bean_index(
        &self,
        tree: WorktreeId,
        cx: &mut App,
    ) -> Result<Arc<BeanIndex>> {
        let slot = self
            .spring_project(tree)
            .context("Spring project unavailable")?;
        self.require_spring_access(slot.jdt, cx)?;
        ensure!(
            matches!(
                slot.status,
                super::SpringStatus::Ready | super::SpringStatus::Incomplete
            ) && slot.serving()
                && !slot.has_unsaved_changes(cx),
            "Save changes and wait for Spring indexing"
        );
        slot.index
            .as_ref()
            .filter(|index| index.revision == slot.revision)
            .cloned()
            .context("Spring index changed")
    }

    pub fn spring_bean_graph(
        &mut self,
        tree: WorktreeId,
        scenario: Scenario,
        cx: &mut Context<Self>,
    ) -> Task<Result<Arc<BeanGraph>>> {
        let index = match self.current_bean_index(tree, cx) {
            Ok(index) => index,
            Err(error) => return Task::ready(Err(error)),
        };
        // Retain one default view per published index. User-supplied profile
        // and property scenarios belong to the open explorer only.
        let cacheable = scenario == Scenario::default();
        if cacheable
            && let Some(graph) = self
                .spring_project(tree)
                .and_then(|slot| slot.graph.as_ref())
            && Arc::ptr_eq(&graph.index, &index)
        {
            return Task::ready(Ok(graph.clone()));
        }
        cx.spawn(async move |project, cx| {
            let graph = cx
                .background_spawn(async move { Arc::new(BeanGraph::build(index, &scenario)) })
                .await;
            project.update(cx, |project, cx| {
                ensure!(
                    Arc::ptr_eq(&project.current_bean_index(tree, cx)?, &graph.index),
                    "Spring index changed"
                );
                if cacheable
                    && let Some(slot) = project
                        .spring
                        .slots
                        .values_mut()
                        .find(|slot| slot.tree == tree)
                {
                    return Ok(slot.graph.get_or_insert(graph).clone());
                }
                Ok(graph)
            })?
        })
    }
}

#[cfg(any(test, feature = "test-support"))]
impl BeanGraph {
    pub fn synthetic(count: usize) -> Arc<Self> {
        use super::beans::Annotation;
        let mut index = BeanIndex::default();
        let count = count.clamp(1, 100_000);
        let root = std::env::temp_dir().join("bean-graph-fixture");
        for id in 0..count {
            let path = root.join(format!("Service{id:05}.java"));
            let location = |line| Location {
                path: path.clone(),
                range: Range::new(Position::new(line, 4), Position::new(line, 12)),
            };
            let mut targets = Vec::new();
            if id == 0 {
                targets.extend(1..count.min(33));
            } else if id + 1 < count {
                targets.push(id + 1);
            }
            if id % 1000 == 999 {
                targets.push(id - 2);
            }
            let injections = targets
                .into_iter()
                .enumerate()
                .map(|(position, target)| Injection {
                    name: format!("service{target:05}"),
                    ty: format!("sample.Service{target:05}"),
                    location: location(8 + position as u32),
                    annotations: Vec::new(),
                    qualifiers: Vec::new(),
                    value: false,
                    module: "sample".into(),
                    test: false,
                })
                .collect();
            index.beans.push(Bean {
                module: "sample".into(),
                name: format!("bean{id:05}"),
                ty: format!("sample.Service{id:05}"),
                location: location(5),
                aliases: Vec::new(),
                supertypes: Vec::new(),
                annotations: vec![Annotation {
                    name: "Component".into(),
                    ty: "org.springframework.stereotype.Component".into(),
                    meta: false,
                    location: Some(location(4)),
                    attributes: Default::default(),
                }],
                injections,
                qualifiers: Vec::new(),
                profiles: Vec::new(),
                conditional: false,
                primary: false,
                factory: false,
                declared_by: None,
                configuration: false,
                auto_configuration: false,
                boot: false,
                test: false,
            });
        }
        index.index_types();
        Arc::new(Self::build(Arc::new(index), &Scenario::default()))
    }
}

#[cfg(test)]
mod tests;
