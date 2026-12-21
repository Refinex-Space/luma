use super::{BeanGraph, InjectionKind};
use crate::{Project, WorktreeId};
use anyhow::{Context as _, Result, ensure};
use gpui::{App, Context, Task};
use lsp::{LanguageServer, Range};
use parking_lot::RwLock;
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use util::rel_path::RelPath;
use worktree::{Snapshot, WorktreeSettings};

pub(in crate::spring) fn visible_source(
    files: &Snapshot,
    settings: &WorktreeSettings,
    root: &Path,
    path: &Path,
) -> bool {
    let Ok(relative) = path.strip_prefix(root) else {
        return false;
    };
    let Ok(relative) = RelPath::new(relative, files.path_style()) else {
        return false;
    };
    !settings.is_path_private(&relative)
        && !settings.is_path_excluded(&relative)
        && !files.is_path_ignored(&relative)
        && relative.ancestors().all(|ancestor| {
            files.entry_for_path(ancestor).is_none_or(|item| {
                !item.is_external && !item.is_private && item.canonical_path.is_none()
            })
        })
}

#[derive(Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct Symbol {
    kind: u32,
    range: Range,
    selection_range: Range,
    children: Option<Vec<Symbol>>,
}

struct Member {
    range: Range,
    selection: Range,
    kind: InjectionKind,
}

fn members(symbols: Vec<Symbol>) -> Vec<Member> {
    let mut result = Vec::new();
    let mut pending = symbols;
    while let Some(symbol) = pending.pop() {
        if let Some(children) = symbol.children {
            pending.extend(children);
        }
        let kind = match symbol.kind {
            9 => InjectionKind::Constructor,
            8 => InjectionKind::Field,
            6 => InjectionKind::Method,
            _ => continue,
        };
        if symbol.range.start <= symbol.selection_range.start
            && symbol.selection_range.end <= symbol.range.end
            && symbol.selection_range.start < symbol.selection_range.end
        {
            result.push(Member {
                range: symbol.range,
                selection: symbol.selection_range,
                kind,
            });
        }
    }
    result
}

// A Spring Tools injection point carries the identifier's range but no member
// kind. Only JDT's enclosing member can distinguish constructors from methods.
fn classify(symbols: &[Member], point: &super::Injection) -> InjectionKind {
    let range = point.location.range;
    let mut matching = symbols
        .iter()
        .filter(|member| member.range.start <= range.start && range.end <= member.range.end);
    let Some(member) = matching.next() else {
        return InjectionKind::Unknown;
    };
    if matching.next().is_some() {
        return InjectionKind::Unknown;
    }
    if member.kind == InjectionKind::Field {
        // Generated constructors can point back at a field with no injection annotation.
        if range != member.selection
            || !point.annotations.iter().any(|annotation| {
                matches!(
                    annotation.ty.as_str(),
                    "org.springframework.beans.factory.annotation.Autowired"
                        | "jakarta.inject.Inject"
                        | "javax.inject.Inject"
                        | "jakarta.annotation.Resource"
                        | "javax.annotation.Resource"
                )
            })
        {
            return InjectionKind::Unknown;
        }
    } else if range.start < member.selection.end {
        return InjectionKind::Unknown;
    }
    member.kind
}

#[derive(Clone, Default)]
pub(in crate::spring) struct SiteCache(Arc<RwLock<BTreeMap<PathBuf, Vec<Member>>>>);

impl SiteCache {
    fn insert(&self, path: PathBuf, symbols: Vec<Symbol>) {
        let members = members(symbols);
        let mut files = self.0.write();
        if files.len() >= 512 {
            files.clear();
        }
        files.insert(path, members);
    }

    #[cfg(test)]
    pub(super) fn record(&self, path: PathBuf, reply: Value) -> Result<()> {
        self.insert(path, serde_json::from_value(reply)?);
        Ok(())
    }
}

impl BeanGraph {
    // A named @Bean can point inside the annotation's string literal. The
    // JDT method range links that exact declaration to its Java identifier.
    pub(super) fn factory_at(&self, path: &Path, position: lsp::Position) -> Option<usize> {
        let cache = self.index.sites.0.read();
        let mut symbols = cache.get(path)?.iter().filter(|member| {
            member.kind == InjectionKind::Method
                && (member.selection.start..member.selection.end).contains(&position)
        });
        let member = symbols.next()?;
        if symbols.next().is_some() {
            return None;
        }
        let mut result = None;
        for hit in self.locations.get(path)? {
            let bean = self.index.beans.get(hit.bean)?;
            if bean.factory
                && member.range.start <= bean.location.range.start
                && bean.location.range.end <= member.selection.end
            {
                if result.is_some_and(|id| id != hit.bean) {
                    return None;
                }
                result = Some(hit.bean);
            }
        }
        result
    }

    pub fn site(&self, edge: usize) -> InjectionKind {
        let Some(edge) = self.edges.get(edge) else {
            return InjectionKind::Unknown;
        };
        let Some(owner) = self.index.beans.get(edge.from) else {
            return InjectionKind::Unknown;
        };
        if owner.factory {
            return InjectionKind::FactoryMethod;
        }
        let Some(point) = owner.injections.get(edge.injection) else {
            return InjectionKind::Unknown;
        };
        self.index
            .sites
            .0
            .read()
            .get(&point.location.path)
            .map_or(InjectionKind::Unknown, |symbols| classify(symbols, point))
    }
}

enum Members {}
impl lsp::request::Request for Members {
    type Params = Value;
    type Result = Option<Vec<Symbol>>;
    const METHOD: &'static str = "textDocument/documentSymbol";
}

async fn query(server: &LanguageServer, path: &Path) -> Result<Vec<Symbol>> {
    let uri = lsp::Uri::from_file_path(path)
        .ok()
        .context("Invalid Spring document URI")?;
    server
        .request::<Members>(json!({"textDocument":{"uri":uri}}), Duration::from_secs(6))
        .await
        .into_response()
        .map_err(|_| anyhow::anyhow!("JDT member information is unavailable"))?
        .context("No Java document symbols")
}

impl Project {
    pub(in crate::spring) fn spring_member_server(
        &self,
        tree: WorktreeId,
        index: &Arc<crate::spring::beans::BeanIndex>,
        paths: &[PathBuf],
        cx: &mut App,
    ) -> Result<Arc<LanguageServer>> {
        ensure!(
            Arc::ptr_eq(&self.current_bean_index(tree, cx)?, index),
            "Spring index changed"
        );
        let slot = self
            .spring_project(tree)
            .context("Missing Spring project")?;
        let worktree = self
            .worktree_for_id(tree, cx)
            .context("Missing Spring worktree")?;
        let worktree = worktree.read(cx);
        let files = worktree.snapshot();
        let settings = crate::spring::source_settings(tree, cx);
        for path in paths {
            ensure!(
                path.extension()
                    .is_some_and(|extension| extension == "java")
                    && slot.supports_document(path)
                    && visible_source(&files, settings, &slot.snapshot.root, path),
                "Invalid Spring document"
            );
        }
        self.lsp_store()
            .update(cx, |store, cx| store.trusted_jdt(slot.jdt, tree, cx))
    }

    pub fn spring_bean_graph_at(
        &mut self,
        tree: WorktreeId,
        scenario: super::Scenario,
        source: Option<super::Location>,
        cx: &mut Context<Self>,
    ) -> Task<Result<Arc<BeanGraph>>> {
        let build = self.spring_bean_graph(tree, scenario, cx);
        cx.spawn(async move |project, cx| {
            let graph = build.await?;
            if let Some(source) = source
                && graph.at(&source.path, source.range.start).is_none()
                && graph.locations.get(&source.path).is_some_and(|hits| {
                    hits.iter().any(|hit| {
                        graph
                            .index
                            .beans
                            .get(hit.bean)
                            .is_some_and(|bean| bean.factory)
                    })
                })
                && !graph.index.sites.0.read().contains_key(&source.path)
            {
                project
                    .update(cx, |project, cx| {
                        project.load_graph_members(tree, graph.clone(), vec![source.path], cx)
                    })?
                    .await?;
            }
            Ok(graph)
        })
    }

    pub fn load_spring_sites(
        &mut self,
        tree: WorktreeId,
        graph: Arc<BeanGraph>,
        edges: Vec<usize>,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        let paths = {
            let cached = graph.index.sites.0.read();
            edges
                .into_iter()
                .take(256)
                .filter_map(|id| {
                    let edge = graph.edges.get(id)?;
                    let owner = graph.index.beans.get(edge.from)?;
                    let path = &owner.injections.get(edge.injection)?.location.path;
                    (!owner.factory && !cached.contains_key(path)).then(|| path.clone())
                })
                .collect::<BTreeSet<_>>()
                .into_iter()
                .take(32)
                .collect::<Vec<_>>()
        };
        self.load_graph_members(tree, graph, paths, cx)
    }

    fn load_graph_members(
        &self,
        tree: WorktreeId,
        graph: Arc<BeanGraph>,
        paths: Vec<PathBuf>,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        cx.spawn(async move |project, cx| {
            // Even a cache hit must reject a superseded snapshot or revoked trust.
            project.update(cx, |project, cx| {
                project.spring_member_server(tree, &graph.index, &[], cx)
            })??;
            for batch in paths.chunks(4) {
                let server = project.update(cx, |project, cx| {
                    project.spring_member_server(tree, &graph.index, batch, cx)
                })??;
                let results =
                    futures::future::join_all(batch.iter().map(|path| query(&server, path))).await;
                project.update(cx, |project, cx| {
                    ensure!(
                        Arc::ptr_eq(
                            &server,
                            &project.spring_member_server(tree, &graph.index, batch, cx)?
                        ),
                        "Java language server changed"
                    );
                    for (path, result) in batch.iter().zip(results) {
                        match result {
                            Ok(symbols) => graph.index.sites.insert(path.clone(), symbols),
                            Err(error) => log::debug!("Spring injection kind unavailable: {error}"),
                        }
                    }
                    anyhow::Ok(())
                })??;
            }
            Ok(())
        })
    }
}
