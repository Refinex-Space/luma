use super::{Guard, NavigationQuery, NavigationResults, Root};
use crate::{
    Location, LocationLink,
    lsp_command::{
        GetDeclarations, GetDefinitions, GetImplementations, GetReferences, GetTypeDefinitions,
        LspCommand, verified_anchor_range,
    },
    lsp_store::{LanguageServerToQuery, LspStore},
    symbol_trace::wire,
};
use anyhow::Result;
use collections::HashMap;
use futures::future::join_all;
use gpui::{App, AsyncApp, Entity, Task};
use language::{Buffer, ToPointUtf16 as _};
use lsp::{LanguageServerId, request::Request};
use text::{Anchor, PointUtf16};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NavigationKind {
    Definition,
    Declaration,
    TypeDefinition,
    Implementation,
    References,
    ReferencesInFile,
}

#[derive(Default)]
pub struct NavigationReply {
    pub links: Vec<LocationLink>,
    pub omitted: usize,
    pub(crate) guards: Vec<Guard>,
}

impl NavigationReply {
    pub fn with_guard(mut self, current: impl Fn(&App) -> bool + 'static) -> Self {
        self.guards.push(std::rc::Rc::new(current));
        self
    }

    pub fn current(&self, cx: &App) -> bool {
        self.guards.iter().all(|guard| guard(cx))
    }

    pub fn verify(&self, query: &NavigationQuery, cx: &App) -> Option<NavigationResults> {
        if !self.current(cx) {
            return None;
        }
        let mut results = query
            .resolve_for_editor(
                self.links.iter().map(|link| link.target.clone()).collect(),
                cx,
            )?
            .with_omitted(self.omitted);
        results.guards.extend(self.guards.iter().cloned());
        Some(results)
    }
}

impl From<Vec<LocationLink>> for NavigationReply {
    fn from(links: Vec<LocationLink>) -> Self {
        Self {
            links,
            ..Default::default()
        }
    }
}

impl From<Vec<Location>> for NavigationReply {
    fn from(locations: Vec<Location>) -> Self {
        Self {
            links: locations
                .into_iter()
                .map(|target| LocationLink {
                    origin: None,
                    target,
                })
                .collect(),
            ..Default::default()
        }
    }
}

struct Candidate {
    uri: lsp::Uri,
    selection: lsp::Range,
    extent: lsp::Range,
    origin: Option<lsp::Range>,
}

impl From<lsp::Location> for Candidate {
    fn from(item: lsp::Location) -> Self {
        Self {
            uri: item.uri,
            selection: item.range,
            extent: item.range,
            origin: None,
        }
    }
}

struct Candidates(Vec<Candidate>);

impl From<Option<Vec<lsp::Location>>> for Candidates {
    fn from(items: Option<Vec<lsp::Location>>) -> Self {
        Self(
            items
                .unwrap_or_default()
                .into_iter()
                .map(Into::into)
                .collect(),
        )
    }
}

impl From<Option<lsp::GotoDefinitionResponse>> for Candidates {
    fn from(items: Option<lsp::GotoDefinitionResponse>) -> Self {
        use lsp::GotoDefinitionResponse::*;
        match items {
            None => Self(Vec::new()),
            Some(Scalar(item)) => Self(vec![item.into()]),
            Some(Array(items)) => Self::from(Some(items)),
            Some(Link(items)) => Self(
                items
                    .into_iter()
                    .map(|link| Candidate {
                        uri: link.target_uri,
                        selection: link.target_selection_range,
                        extent: link.target_range,
                        origin: link.origin_selection_range,
                    })
                    .collect(),
            ),
        }
    }
}

impl NavigationQuery {
    /// Use the same capability and request machinery as ordinary navigation.
    /// Keep the raw ranges until both the path and the document are verified.
    pub fn request(
        &self,
        kind: NavigationKind,
        anchor: Anchor,
        cx: &mut App,
    ) -> Task<Result<NavigationReply>> {
        let source = &self.origin.source.buffer;
        if !self.current(cx) || !anchor.is_valid(source.read(cx).as_text_snapshot()) {
            return Task::ready(Err(anyhow::anyhow!(i18n::t(
                "Results changed. Run the query again."
            ))));
        }
        let position = anchor.to_point_utf16(source.read(cx));
        let tasks = match kind {
            NavigationKind::Definition => {
                self.send(GetDefinitions { position }, position, kind, cx)
            }
            NavigationKind::Declaration => {
                self.send(GetDeclarations { position }, position, kind, cx)
            }
            NavigationKind::Implementation => {
                self.send(GetImplementations { position }, position, kind, cx)
            }
            NavigationKind::TypeDefinition => {
                self.send(GetTypeDefinitions { position }, position, kind, cx)
            }
            NavigationKind::References | NavigationKind::ReferencesInFile => {
                self.send(GetReferences { position }, position, kind, cx)
            }
        };
        let spring = if kind == NavigationKind::Definition {
            self.origin
                .project
                .update(cx, |owner, cx| {
                    owner.checked_spring_definitions(source, position, self.clone(), cx)
                })
                .ok()
                .flatten()
        } else {
            None
        };
        let query = self.clone();
        cx.spawn(async move |cx| {
            let mut result = NavigationReply::default();
            let mut failure = None;
            for response in join_all(tasks).await {
                match response {
                    Ok(reply) => {
                        result.links.extend(reply.links);
                        result.guards.extend(reply.guards);
                        result.omitted += reply.omitted;
                    }
                    Err(error) => {
                        result.omitted += 1;
                        failure.get_or_insert(error);
                    }
                }
            }
            if let Some(spring) = spring {
                let response = spring.await;
                result.links.extend(response.links);
                result.guards.extend(response.guards);
                result.omitted = result.omitted.saturating_add(response.omitted);
            }
            if !cx.update(|cx| query.current(cx)) {
                anyhow::bail!("{}", i18n::t("Results changed. Run the query again."));
            }
            if result.links.is_empty()
                && let Some(error) = failure
            {
                return Err(error);
            }
            Ok(result)
        })
    }

    fn send<R>(
        &self,
        request: R,
        position: PointUtf16,
        kind: NavigationKind,
        cx: &mut App,
    ) -> Vec<Task<Result<NavigationReply>>>
    where
        R: LspCommand + Clone,
        <R::LspRequest as Request>::Params: Send,
        <R::LspRequest as Request>::Result: Send + Into<Candidates>,
        NavigationReply: From<R::Response>,
    {
        let Some(project) = self.origin.project.upgrade() else {
            return Vec::new();
        };
        let store = project.read(cx).lsp_store();
        let source = &self.origin.source.buffer;
        let scope = source.read(cx).snapshot().language_scope_at(position);
        store.update(cx, |store, cx| {
            let mut servers = store
                .language_server_ids_for_request(source, &request, cx)
                .into_iter()
                .filter(|id| self.origin.servers.contains_key(id))
                .filter(|id| {
                    scope.as_ref().is_none_or(|scope| {
                        store
                            .language_server_adapter_for_id(*id)
                            .is_some_and(|adapter| scope.language_allowed(&adapter.name))
                    })
                })
                .collect::<Vec<_>>();
            servers.sort_unstable();
            servers
                .into_iter()
                .map(|id| {
                    let query = self.clone();
                    store.request_local_lsp(
                        source.clone(),
                        LanguageServerToQuery::Other(id),
                        request.clone(),
                        move |_, message, store, _, id, cx| {
                            query.decode(message.into(), kind, store, id, cx)
                        },
                        cx,
                    )
                })
                .collect()
        })
    }

    pub(crate) fn accepts_uri(&self, uri: &lsp::Uri, cx: &App) -> bool {
        if !self.current(cx) {
            return false;
        }
        if uri.scheme() == "jdt" {
            // The existing class source resolver independently verifies the
            // imported library and server before returning a read-only buffer.
            return true;
        }
        let Some(project) = self.origin.project.upgrade() else {
            return false;
        };
        let project = project.read(cx);
        self.inputs.roots.iter().any(|(&id, (root, snapshot))| {
            let Some(path) = wire::path(uri.as_str(), snapshot) else {
                return false;
            };
            snapshot
                .entry_for_path(&path.path)
                .is_some_and(|entry| project.entry_for_path(&path, cx) == Some(entry))
                && Root::capture(project, id, cx).as_ref() == Some(root)
                && crate::symbol_index::can_inspect_source(project, &path, false, cx)
        })
    }

    async fn decode(
        self,
        candidates: Candidates,
        kind: NavigationKind,
        store: Entity<LspStore>,
        server: LanguageServerId,
        mut cx: AsyncApp,
    ) -> Result<NavigationReply> {
        let mut opened: HashMap<lsp::Uri, Option<Entity<Buffer>>> = HashMap::default();
        let mut result = NavigationReply::default();
        let mut failure = None;
        let source_only = kind == NavigationKind::ReferencesInFile;
        let source = &self.origin.source;
        let source_tree = self.inputs.roots.get(&source.path.worktree_id);
        for item in candidates.0 {
            // The references protocol can return the whole project. A document
            // query must never load a sibling file or a class attachment.
            if source_only
                && source_tree
                    .and_then(|(_, tree)| wire::path(item.uri.as_str(), tree))
                    .as_ref()
                    != Some(&source.path)
            {
                continue;
            }
            if item.extent.start > item.selection.start
                || item.selection.start > item.selection.end
                || item.selection.end > item.extent.end
            {
                result.omitted += 1;
                continue;
            }
            let origin = if let Some(range) = item.origin {
                let source = &self.origin.source.buffer;
                let Some(range) =
                    source.read_with(&cx, |buffer, _| verified_anchor_range(range, buffer))
                else {
                    result.omitted += 1;
                    continue;
                };
                Some(Location {
                    buffer: source.clone(),
                    range,
                })
            } else {
                None
            };
            let target = if source_only {
                Some(source.buffer.clone())
            } else if let Some(cached) = opened.get(&item.uri) {
                cached.clone()
            } else {
                let target = if cx.update(|cx| self.accepts_uri(&item.uri, cx)) {
                    store
                        .update(&mut cx, |owner, cx| {
                            owner.open_local_symbol_buffer(item.uri.clone(), server, cx)
                        })
                        .await
                        .unwrap_or_else(|error| {
                            failure.get_or_insert(error);
                            None
                        })
                } else {
                    None
                };
                opened.insert(item.uri, target.clone());
                target
            };
            let Some(target) = target else {
                result.omitted += 1;
                continue;
            };
            let selection = target.read_with(&cx, |buffer, _| {
                verified_anchor_range(item.extent, buffer)?;
                verified_anchor_range(item.selection, buffer)
            });
            let Some(range) = selection else {
                result.omitted += 1;
                continue;
            };
            result.links.push(LocationLink {
                origin,
                target: Location {
                    buffer: target,
                    range,
                },
            });
        }
        if result.links.is_empty()
            && let Some(error) = failure
        {
            return Err(error.context("No verified source locations"));
        }
        Ok(result)
    }
}
