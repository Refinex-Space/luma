use super::beans::{BeanIndex, Location};
use crate::{Project, WorktreeId};
use anyhow::{Context as _, Result, ensure};
use gpui::{AppContext as _, Context, Task};
use lsp::Position;
use serde::Deserialize;
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    sync::Arc,
};

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub enum Filter {
    #[default]
    All,
    Conflicts,
    Uncertain,
    Inherited,
    Functional,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
pub enum Origin {
    Direct,
    Composed,
    Inherited,
    Functional,
    Indexed,
}

#[derive(Clone, Debug)]
pub struct Parameter {
    pub kind: String,
    pub name: String,
    pub ty: Option<String>,
    pub required: bool,
    pub location: Option<Location>,
}

#[derive(Clone, Debug)]
pub struct Endpoint {
    pub module: String,
    pub test: bool,
    pub controller: String,
    pub method: String,
    pub path: String,
    pub methods: Vec<String>,
    pub params: Vec<String>,
    pub headers: Vec<String>,
    pub consumes: Vec<String>,
    pub produces: Vec<String>,
    pub version: Option<String>,
    pub parameters: Vec<Parameter>,
    pub response_body: bool,
    pub response_type: Option<String>,
    pub origin: Origin,
    pub uncertain: bool,
    pub conflicts: Vec<usize>,
    pub location: Location,
    pub mapping: Location,
    pub controller_location: Location,
    pub declaration: Location,
    pub contract: Option<Location>,
    contract_declaration: Option<Location>,
    pub type_mapping: Option<Location>,
    pub(super) paths: Arc<[String]>,
}

pub struct EndpointIndex {
    pub index: Arc<BeanIndex>,
    pub endpoints: Vec<Endpoint>,
    pub omitted: usize,
    pub limited: bool,
    by_file: BTreeMap<PathBuf, Vec<SourceRange>>,
    terms: Vec<(String, String)>,
}

#[cfg(test)]
mod tests;

struct SourceRange {
    id: usize,
    range: lsp::Range,
    furthest_end: Position,
}

fn locations(rows: &[Endpoint]) -> BTreeMap<PathBuf, Vec<SourceRange>> {
    let mut files = BTreeMap::<PathBuf, Vec<SourceRange>>::new();
    for (id, row) in rows.iter().enumerate() {
        for location in [
            &row.declaration,
            &row.location,
            &row.mapping,
            &row.controller_location,
        ]
        .into_iter()
        .chain(&row.type_mapping)
        .chain(&row.contract)
        .chain(&row.contract_declaration)
        .chain(
            row.parameters
                .iter()
                .filter_map(|parameter| parameter.location.as_ref()),
        ) {
            let ranges = files.entry(location.path.clone()).or_default();
            if ranges
                .last()
                .is_some_and(|last| last.id == id && last.range == location.range)
            {
                continue;
            }
            ranges.push(SourceRange {
                id,
                range: location.range,
                furthest_end: location.range.end,
            });
        }
    }
    for ranges in files.values_mut() {
        ranges.sort_unstable_by_key(|hit| hit.range.start);
        let mut end = Position::default();
        for hit in ranges {
            end = end.max(hit.range.end);
            hit.furthest_end = end;
        }
    }
    files
}

pub(crate) fn route_template(value: &str) -> bool {
    if value.len() > 512 || !value.starts_with('/') || value.contains("//") {
        return false;
    }
    value.split('/').all(|segment| {
        if let Some(variable) = segment.strip_prefix('{').and_then(|s| s.strip_suffix('}')) {
            return crate::java_project::identifier(variable.strip_prefix('*').unwrap_or(variable));
        }
        !matches!(segment, "." | "..")
            && segment
                .chars()
                .all(|c| c.is_alphanumeric() || matches!(c, '-' | '_' | '.' | '*'))
    })
}

fn method_matches(endpoint: &Endpoint, method: &str) -> bool {
    if method.eq_ignore_ascii_case("ANY") {
        return endpoint.methods.is_empty();
    }
    endpoint.methods.is_empty()
        || endpoint
            .methods
            .iter()
            .any(|value| value.eq_ignore_ascii_case(method))
}

// Template completion is deliberately a search operation. It does not assert which
// handler a running application would select or run arbitrary Java regexes.
fn template_matches(template: &str, query: &str) -> bool {
    let mut parts = query.split('/');
    for segment in template.split('/') {
        if segment == "**" || segment.starts_with("{*") && segment.ends_with('}') {
            return true;
        }
        let Some(value) = parts.next() else {
            return false;
        };
        if segment == value || segment == "*" && !value.is_empty() {
            continue;
        }
        let Some((prefix, rest)) = segment.split_once('{') else {
            return false;
        };
        let Some((parameter, suffix)) = rest.rsplit_once('}') else {
            return false;
        };
        if parameter.is_empty()
            || prefix.ends_with('$')
            || prefix.ends_with('#')
            || !value.starts_with(prefix)
            || !value.ends_with(suffix)
            || value.len() <= prefix.len() + suffix.len()
        {
            return false;
        }
    }
    parts.next().is_none()
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct Conditions<'a> {
    paths: &'a [String],
    methods: &'a [String],
    params: &'a [String],
    headers: Vec<String>,
    consumes: &'a [String],
    produces: &'a [String],
    version: Option<&'a str>,
}

impl EndpointIndex {
    fn assemble(
        index: Arc<BeanIndex>,
        mut endpoints: Vec<Endpoint>,
        mut omitted: usize,
        limited: bool,
    ) -> Self {
        endpoints.sort_by(|a, b| {
            (&a.path, &a.methods, &a.controller, &a.method, &a.module).cmp(&(
                &b.path,
                &b.methods,
                &b.controller,
                &b.method,
                &b.module,
            ))
        });
        let by_file = locations(&endpoints);
        let mut groups = BTreeMap::new();
        let mut terms = Vec::with_capacity(endpoints.len());
        for (id, row) in endpoints.iter().enumerate() {
            let mut words = vec![row.controller.as_str(), &row.method, &row.path, &row.module];
            words.extend(row.methods.iter().map(String::as_str));
            if row.methods.is_empty() {
                words.push("ANY");
            }
            terms.push((words.join(" ").to_lowercase(), row.path.to_lowercase()));
            // A mapping's identity includes all of its alternatives. Two handlers
            // that happen to share just one expanded URL have different registry keys.
            if row.uncertain || row.origin == Origin::Functional {
                continue;
            }
            let mut headers: Vec<_> = row
                .headers
                .iter()
                .map(|header| {
                    let (name, value) = header.split_at(header.find('=').unwrap_or(header.len()));
                    format!("{}{value}", name.to_ascii_lowercase())
                })
                .collect();
            headers.sort_unstable();
            groups
                .entry((
                    &row.path,
                    Conditions {
                        paths: &row.paths,
                        methods: &row.methods,
                        params: &row.params,
                        headers,
                        consumes: &row.consumes,
                        produces: &row.produces,
                        version: row.version.as_deref(),
                    },
                ))
                .or_insert_with(Vec::new)
                .push(id);
        }
        let mut conflicts = Vec::new();
        for ids in groups.into_values().filter(|ids| ids.len() > 1) {
            if ids.len() > 128 {
                omitted += ids.len();
                continue;
            }
            for &first in &ids {
                let left = &endpoints[first];
                let others = ids
                    .iter()
                    .copied()
                    .filter(|&second| {
                        let right = &endpoints[second];
                        if left.test != right.test
                            || left.controller == right.controller
                                && left.location == right.location
                        {
                            return false;
                        }
                        index.visible(&left.module, left.test, &right.module, right.test)
                            || index.visible(&right.module, right.test, &left.module, left.test)
                    })
                    .collect();
                conflicts.push((first, others));
            }
        }
        for (id, others) in conflicts {
            endpoints[id].conflicts = others;
        }
        Self {
            index,
            endpoints,
            omitted,
            limited,
            by_file,
            terms,
        }
    }

    pub fn at(&self, path: &Path, position: Position) -> Vec<usize> {
        let Some(hits) = self.by_file.get(path) else {
            return Vec::new();
        };
        // A class-level path may point to every handler while the cursor is
        // also inside a method. Walk only overlapping half-open intervals.
        let last = hits.partition_point(|hit| hit.range.start <= position);
        let mut ids = Vec::new();
        for hit in hits[..last].iter().rev() {
            if hit.furthest_end <= position {
                break;
            }
            if hit.range.end > position {
                ids.push(hit.id);
            }
        }
        ids.sort_unstable();
        ids.dedup();
        ids
    }

    pub fn search(&self, query: &str, method: Option<&str>, filter: Filter) -> Vec<usize> {
        let query = query.trim().to_lowercase();
        let words: Vec<_> = query
            .split_whitespace()
            .map(|word| {
                let path = if word.starts_with("https://") || word.starts_with("http://") {
                    word.split_once("://")
                        .and_then(|(_, rest)| rest.find('/').map(|i| &rest[i..]))
                        .unwrap_or(word)
                } else {
                    word
                };
                if path.starts_with('/') {
                    path.split(['?', '#']).next().unwrap_or(path)
                } else {
                    word
                }
            })
            .collect();
        self.endpoints
            .iter()
            .zip(&self.terms)
            .enumerate()
            .filter_map(|(id, (row, (terms, pattern)))| {
                if !match filter {
                    Filter::All => true,
                    Filter::Conflicts => !row.conflicts.is_empty(),
                    Filter::Uncertain => row.uncertain,
                    Filter::Inherited => row.origin == Origin::Inherited,
                    Filter::Functional => row.origin == Origin::Functional,
                } || method.is_some_and(|method| !method_matches(row, method))
                {
                    return None;
                }
                words
                    .iter()
                    .all(|word| match *word {
                        "get" | "post" | "put" | "patch" | "delete" | "head" | "options"
                        | "trace" | "any" => method_matches(row, word),
                        path if path.starts_with('/') => {
                            pattern.contains(path)
                                || ((pattern.contains('{') || pattern.contains('*'))
                                    && template_matches(pattern, path))
                        }
                        term => terms.contains(term),
                    })
                    .then_some(id)
            })
            .collect()
    }
}

#[cfg(any(test, feature = "test-support"))]
impl EndpointIndex {
    pub fn reindex_test_locations(&mut self) {
        self.by_file = locations(&self.endpoints);
    }

    pub fn synthetic(count: usize) -> Arc<Self> {
        let rows = (0..count)
            .map(|id| {
                let location = Location {
                    path: PathBuf::from("/sample/ItemController.java"),
                    range: lsp::Range::new(
                        Position::new(id as u32, 0),
                        Position::new(id as u32, 10),
                    ),
                };
                let path = format!("/api/items/{id}");
                Endpoint {
                    module: "application".into(),
                    controller: "sample.ItemController".into(),
                    method: format!("item{id}"),
                    paths: Arc::from([path.clone()]),
                    path,
                    methods: vec![if id % 2 == 0 { "GET" } else { "POST" }.into()],
                    params: Vec::new(),
                    headers: Vec::new(),
                    consumes: Vec::new(),
                    produces: Vec::new(),
                    version: None,
                    parameters: Vec::new(),
                    response_body: true,
                    response_type: Some("java.lang.String".into()),
                    origin: Origin::Direct,
                    uncertain: false,
                    conflicts: Vec::new(),
                    controller_location: location.clone(),
                    mapping: location.clone(),
                    declaration: location.clone(),
                    contract: None,
                    contract_declaration: None,
                    type_mapping: None,
                    location,
                    test: false,
                }
            })
            .collect();
        Arc::new(Self::assemble(Arc::default(), rows, 0, false))
    }
}

mod reader;

fn is_controller(bean: &super::beans::Bean) -> bool {
    !bean.factory
        && bean.annotations.iter().any(|annotation| {
            matches!(
                annotation.ty.as_str(),
                "org.springframework.stereotype.Controller"
                    | "org.springframework.web.bind.annotation.RestController"
            )
        })
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WebMapping {
    path: String,
    http_methods: Option<Vec<String>>,
    content_types: Option<Vec<String>>,
    accept_types: Option<Vec<String>>,
    version: Option<String>,
    method_signature: Option<String>,
    handler_class: Option<String>,
    handler_method: Option<String>,
    range: lsp::Range,
}

fn indexed_mappings(index: &BeanIndex, replies: &super::Replies) -> (Vec<Endpoint>, usize) {
    let owners: BTreeMap<_, _> = index
        .beans
        .iter()
        .map(|bean| {
            (
                (
                    bean.module.as_str(),
                    &bean.location.path,
                    bean.location.range.start,
                    bean.ty.as_str(),
                ),
                bean,
            )
        })
        .collect();
    let mut rows = Vec::new();
    let mut omitted = 0;
    for (module, reply) in replies {
        for symbol in reply.as_array().into_iter().flatten() {
            let Some(ty) = symbol["type"].as_str() else {
                continue;
            };
            let Ok(location) = serde_json::from_value::<Location>(symbol["location"].clone())
            else {
                continue;
            };
            let Some(bean) =
                owners.get(&(module.as_str(), &location.path, location.range.start, ty))
            else {
                continue;
            };
            for child in symbol["children"].as_array().into_iter().flatten() {
                if !child["path"].is_string()
                    || !(child["methodSignature"].is_string()
                        || child["handlerMethod"].is_string()
                        || child["handlerClass"].is_string())
                {
                    continue;
                }
                let Ok(value) = serde_json::from_value::<WebMapping>(child.clone()) else {
                    omitted += 1;
                    continue;
                };
                let (origin, controller, method) =
                    if value.handler_method.is_some() || value.handler_class.is_some() {
                        (
                            Origin::Functional,
                            value.handler_class.unwrap_or_else(|| bean.ty.clone()),
                            value.handler_method.unwrap_or_else(|| bean.name.clone()),
                        )
                    } else if is_controller(bean) {
                        let Some(method) = value
                            .method_signature
                            .as_deref()
                            .and_then(|s| s.split_once('('))
                            .and_then(|(s, _)| s.rsplit('.').next())
                        else {
                            omitted += 1;
                            continue;
                        };
                        (Origin::Indexed, bean.ty.clone(), method.to_owned())
                    } else {
                        // Feign clients and HttpExchange consumers are also indexed as URL symbols.
                        continue;
                    };
                if value.range.end <= value.range.start {
                    omitted += 1;
                    continue;
                }
                let mapping = Location {
                    path: bean.location.path.clone(),
                    range: value.range,
                };
                rows.push(Endpoint {
                    module: module.clone(),
                    controller,
                    method,
                    path: String::new(),
                    paths: Arc::from([value.path]),
                    methods: value.http_methods.unwrap_or_default(),
                    params: Vec::new(),
                    headers: Vec::new(),
                    consumes: value.accept_types.unwrap_or_default(),
                    produces: value.content_types.unwrap_or_default(),
                    version: value.version,
                    parameters: Vec::new(),
                    response_body: bean
                        .annotations
                        .iter()
                        .any(|a| a.ty == "org.springframework.web.bind.annotation.ResponseBody"),
                    response_type: None,
                    origin,
                    uncertain: true,
                    conflicts: Vec::new(),
                    test: bean.test,
                    location: mapping.clone(),
                    declaration: mapping.clone(),
                    contract: None,
                    contract_declaration: None,
                    type_mapping: None,
                    mapping,
                    controller_location: bean.location.clone(),
                });
            }
        }
    }
    (rows, omitted)
}

fn sensitive(name: &str) -> bool {
    super::graph::sensitive_key(name) || name.to_ascii_lowercase().contains("signature")
}

fn includes_private_value(value: &str) -> bool {
    value.split(['?', '&', ';', '{']).any(|part| {
        part.split_once(['=', ':'])
            .is_some_and(|(key, _)| sensitive(key))
    })
}

fn normalized(mut row: Endpoint) -> Option<Endpoint> {
    if [&row.controller, &row.method]
        .into_iter()
        .chain(&row.version)
        .chain(&row.response_type)
        .any(|s| s.len() > 4096 || s.chars().any(char::is_control) || includes_private_value(s))
        || row.parameters.iter().any(|p| {
            p.name.len() > 1024
                || p.name.chars().any(char::is_control)
                || p.ty
                    .as_ref()
                    .is_some_and(|ty| ty.len() > 4096 || ty.chars().any(char::is_control))
        })
        || row.controller.is_empty()
        || row.method.is_empty()
        || row.paths.is_empty()
        || row.paths.len() > 1024
        || row.paths.iter().any(|path| {
            path.len() > 4096 || path.chars().any(char::is_control) || includes_private_value(path)
        })
    {
        return None;
    }
    if row
        .paths
        .iter()
        .any(|s| s.contains("${") || s.contains("#{"))
    {
        row.uncertain = true;
    }
    if !row.methods.iter().all(|value| {
        matches!(
            value.as_str(),
            "GET" | "HEAD" | "POST" | "PUT" | "PATCH" | "DELETE" | "OPTIONS" | "TRACE"
        )
    }) {
        return None;
    }
    for field in [&mut row.params, &mut row.headers] {
        for expr in field.iter_mut() {
            if let Some((key, _)) = expr.split_once('=') {
                if sensitive(key) || includes_private_value(expr) {
                    *expr = format!("{key}=•••");
                    row.uncertain = true;
                }
            }
        }
    }
    for values in [
        &mut row.params,
        &mut row.headers,
        &mut row.methods,
        &mut row.consumes,
        &mut row.produces,
    ] {
        if values.len() > 256
            || values
                .iter()
                .any(|s| s.len() > 4096 || s.chars().any(char::is_control))
        {
            return None;
        }
        values.sort_unstable();
        values.dedup();
    }
    let mut paths = row.paths.to_vec();
    for path in &mut paths {
        if path.is_empty() {
            *path = "/".into();
        }
    }
    paths.sort_unstable();
    paths.dedup();
    row.paths = paths.into();
    Some(row)
}

impl EndpointIndex {
    fn merge(
        index: Arc<BeanIndex>,
        mut handlers: Vec<Endpoint>,
        fallback: Vec<Endpoint>,
        mut omitted: usize,
        limited: bool,
    ) -> Self {
        // A composed annotation may appear at the parent path with no HTTP
        // predicate in Spring Tools. Join by declaration rather than guessed URL.
        let mut resolved = BTreeMap::new();
        for row in &handlers {
            resolved
                .entry((
                    row.module.as_str(),
                    row.controller.as_str(),
                    row.method.as_str(),
                    row.mapping.path.as_path(),
                ))
                .or_insert_with(Vec::new)
                .push(row.mapping.range);
        }
        let extra = fallback
            .into_iter()
            .filter(|row| {
                row.origin == Origin::Functional
                    || !resolved
                        .get(&(
                            row.module.as_str(),
                            row.controller.as_str(),
                            row.method.as_str(),
                            row.mapping.path.as_path(),
                        ))
                        .is_some_and(|ranges| {
                            ranges.iter().any(|range| {
                                range.start < row.mapping.range.end
                                    && row.mapping.range.start < range.end
                            })
                        })
            })
            .collect::<Vec<_>>();
        drop(resolved);
        handlers.extend(extra);
        let mut endpoints = Vec::new();
        let mut seen = BTreeSet::new();
        let mut budget = 64 * 1024 * 1024usize;
        for handler in handlers {
            let Some(row) = normalized(handler) else {
                omitted += 1;
                continue;
            };
            let weight = 512
                + row.module.len()
                + row.controller.len()
                + row.method.len()
                + row.version.as_ref().map_or(0, String::len)
                + row.response_type.as_ref().map_or(0, String::len)
                + row
                    .parameters
                    .iter()
                    .map(|p| {
                        96 + p.kind.len() + p.name.len() + p.ty.as_ref().map_or(0, String::len)
                    })
                    .sum::<usize>()
                + [&row.headers, &row.params, &row.consumes, &row.produces]
                    .into_iter()
                    .flatten()
                    .map(|s| s.len() + 24)
                    .sum::<usize>();
            let bytes = weight.saturating_mul(row.paths.len())
                + row.paths.iter().map(String::len).sum::<usize>();
            if bytes > budget || endpoints.len() + row.paths.len() > 50000 {
                omitted = omitted.saturating_add(row.paths.len());
                continue;
            }
            budget -= bytes;
            for path in row.paths.iter() {
                if !seen.insert((
                    row.module.clone(),
                    row.controller.clone(),
                    row.method.clone(),
                    row.mapping.path.clone(),
                    row.mapping.range.start,
                    path.clone(),
                    row.methods.clone(),
                )) {
                    continue;
                }
                endpoints.push(Endpoint {
                    path: path.clone(),
                    ..row.clone()
                });
            }
        }
        Self::assemble(index, endpoints, omitted, limited)
    }
}

fn functional_targets(
    index: &BeanIndex,
    mappings: &mut [Endpoint],
) -> BTreeMap<PathBuf, Vec<usize>> {
    let mut targets = BTreeMap::<PathBuf, Vec<usize>>::new();
    for (id, row) in mappings
        .iter_mut()
        .enumerate()
        .filter(|(_, row)| row.origin == Origin::Functional)
    {
        if let Some((signature, _)) = row.method.split_once('(')
            && let Some(method) = signature.split_whitespace().last()
            && !method.is_empty()
        {
            row.method = method.to_owned();
        }
        let mut candidates = index
            .definition_ids(&row.controller)
            .iter()
            .filter_map(|&id| index.beans.get(id))
            .filter(|bean| {
                !bean.factory
                    && bean.ty == row.controller
                    && index.visible(&row.module, row.test, &bean.module, bean.test)
            });
        if let Some(bean) = candidates.next()
            && candidates.next().is_none()
        {
            row.controller_location = bean.location.clone();
            targets
                .entry(bean.location.path.clone())
                .or_default()
                .push(id);
        }
    }
    targets
}

fn link_handler(endpoint: &mut Endpoint, symbols: &[lsp::DocumentSymbol]) {
    let Some(children) = symbols
        .iter()
        .find(|symbol| symbol.selection_range == endpoint.controller_location.range)
        .and_then(|symbol| symbol.children.as_ref())
    else {
        return;
    };
    let mut methods = children.iter().filter(|symbol| {
        symbol.kind == lsp::SymbolKind::METHOD
            && symbol.name.split('(').next() == Some(endpoint.method.as_str())
            && symbol.range.start <= symbol.selection_range.start
            && symbol.selection_range.start < symbol.selection_range.end
            && symbol.selection_range.end <= symbol.range.end
    });
    // Spring Tools exposes a formatted signature for a router method reference.
    // Don't guess which overload it describes from the display text.
    if let Some(method) = methods.next()
        && methods.next().is_none()
    {
        let path = &endpoint.controller_location.path;
        endpoint.location = Location {
            path: path.clone(),
            range: method.selection_range,
        };
        endpoint.declaration = Location {
            path: path.clone(),
            range: method.range,
        };
    }
}

async fn handler_symbols(
    java: &lsp::LanguageServer,
    path: &Path,
) -> Result<Vec<lsp::DocumentSymbol>> {
    let uri = lsp::Uri::from_file_path(path)
        .ok()
        .context("Invalid Java handler URI")?;
    let params = serde_json::from_value(serde_json::json!({"textDocument":{"uri":uri}}))?;
    let result = java
        .request::<lsp::request::DocumentSymbolRequest>(params, std::time::Duration::from_secs(4))
        .await
        .into_response()?;
    match result {
        Some(lsp::DocumentSymbolResponse::Nested(symbols)) => Ok(symbols),
        _ => anyhow::bail!("Handler symbols unavailable"),
    }
}

impl Project {
    pub fn spring_endpoints(
        &mut self,
        tree: WorktreeId,
        cx: &mut Context<Self>,
    ) -> Task<Result<Arc<EndpointIndex>>> {
        let index = match self.current_bean_index(tree, cx) {
            Ok(index) => index,
            Err(error) => return Task::ready(Err(error)),
        };
        let Some(slot) = self.spring_project(tree) else {
            return Task::ready(Err(anyhow::anyhow!("No Spring project")));
        };
        if let Some(current) = &slot.endpoints
            && Arc::ptr_eq(&index, &current.index)
            && !current.limited
        {
            return Task::ready(Ok(current.clone()));
        }
        let Some(worktree) = self.worktree_for_id(tree, cx) else {
            return Task::ready(Err(anyhow::anyhow!("Spring worktree closed")));
        };
        let (scan, scan_task) = super::scan_channel(
            worktree.clone(),
            Arc::downgrade(&slot.endpoint_lifetime),
            cx,
        );
        let input = reader::Input {
            scan,
            executor: cx.background_executor().clone(),
            index,
            project: slot.snapshot.clone(),
            modules: slot.modules.clone(),
            fs: self.fs().clone(),
            files: worktree.read(cx).snapshot(),
            settings: super::source_settings(tree, cx).clone(),
            launch: slot.launch.clone(),
            others: slot.other_roots.clone(),
            lifetime: Arc::downgrade(&slot.endpoint_lifetime),
        };
        let replies = slot.replies.clone();
        cx.spawn(async move |project, cx| {
            let _scan_task = scan_task;
            let (index, handlers, mut fallback, missing, limited, targets) = cx
                .background_spawn(async move {
                    let (fallback, skipped) = indexed_mappings(&input.index, &replies);
                    let mut limited = false;
                    let (handlers, missing) = match reader::read(&input).await {
                        Ok(handlers) => handlers,
                        Err(_) if !fallback.is_empty() => {
                            limited = true;
                            (Vec::new(), 0)
                        }
                        Err(_) => anyhow::bail!(
                            "Spring mapping analysis unavailable. Check Spring Tools and its JDK."
                        ),
                    };
                    let mut fallback = fallback;
                    let targets = functional_targets(&input.index, &mut fallback);
                    anyhow::Ok((
                        input.index,
                        handlers,
                        fallback,
                        missing.saturating_add(skipped),
                        limited,
                        targets,
                    ))
                })
                .await?;
            let files: Vec<_> = targets.keys().take(32).cloned().collect();
            for batch in files.chunks(4) {
                let java = project.update(cx, |project, cx| {
                    project.spring_member_server(tree, &index, batch, cx)
                })??;
                let results = futures::future::join_all(
                    batch.iter().map(|path| handler_symbols(&java, path)),
                )
                .await;
                project.update(cx, |project, cx| {
                    ensure!(
                        Arc::ptr_eq(
                            &java,
                            &project.spring_member_server(tree, &index, batch, cx)?
                        ),
                        "Java language server changed"
                    );
                    anyhow::Ok(())
                })??;
                for (path, result) in batch.iter().zip(results) {
                    match result {
                        Ok(symbols) => {
                            for &id in targets.get(path).into_iter().flatten() {
                                if let Some(endpoint) = fallback.get_mut(id) {
                                    link_handler(endpoint, &symbols);
                                }
                            }
                        }
                        Err(_) => log::debug!("No verified WebFlux handler location"),
                    }
                }
            }
            let result = cx
                .background_spawn(async move {
                    Arc::new(EndpointIndex::merge(
                        index, handlers, fallback, missing, limited,
                    ))
                })
                .await;
            project.update(cx, |project, cx| {
                ensure!(
                    Arc::ptr_eq(&project.current_bean_index(tree, cx)?, &result.index),
                    "Spring index changed"
                );
                let slot = project
                    .spring
                    .slots
                    .values_mut()
                    .find(|slot| slot.tree == tree)
                    .context("Spring project closed")?;
                if !result.limited {
                    slot.endpoints = Some(result.clone());
                }
                Ok(result)
            })?
        })
    }
}
