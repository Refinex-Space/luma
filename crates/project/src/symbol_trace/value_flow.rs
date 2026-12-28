mod packages;

use super::*;
use crate::lsp_store::OpenLspBufferHandle;
use language::{
    BufferSnapshot, ToOffset as _,
    value_flow::{self as graph, Binding, Direction, Dispatch, IncompleteReason, Query, Trace},
};
use std::ops::Range;
use util::ResultExt as _;

const DOCUMENTS: usize = 12;
const REQUESTS: usize = 24;
const BYTES: usize = 8 * 1024 * 1024;
const DEADLINE: Duration = Duration::from_secs(3);

/// A row is meaningful only with the exact set of documents that proved its call path.
pub struct ValueTrace {
    trace: Trace,
    buffers: Vec<Entity<Buffer>>,
    access: Access,
    _registrations: Option<Task<()>>,
}

struct Access {
    trust: WeakEntity<crate::trusted_worktrees::TrustedWorktreesStore>,
    guard: SymbolTrace,
    server: Option<LanguageServerId>,
    java_revision: Option<u64>,
    versions: Vec<(Entity<Buffer>, i32)>,
    manifests: packages::Watch,
}

#[derive(Clone)]
struct Endpoint {
    path: ProjectPath,
    document: usize,
    range: Range<usize>,
}

#[derive(Clone, Copy)]
enum Edge<'a> {
    Incoming,
    Outgoing,
    Type { caller: &'a ProjectPath },
}

struct Session<'a> {
    access: &'a mut Access,
    buffers: &'a mut Vec<Entity<Buffer>>,
    project: &'a Entity<Project>,
}

struct Scan {
    server: LanguageServerId,
    collection: Collection,
    bindings: Vec<Binding>,
    catalog: packages::Catalog,
    registrations: Vec<OpenLspBufferHandle>,
    _pending_documents: Vec<Entity<Buffer>>,
    dispatches: Vec<Dispatch>,
    type_bindings: Vec<Binding>,
    type_definitions: BTreeMap<(usize, usize, usize), Option<(ProjectPath, wire::Target)>>,
    implementations: BTreeMap<(usize, usize, usize), Vec<(ProjectPath, wire::Target)>>,
    visited: Vec<Query>,
    requests: usize,
    bytes: usize,
    reasons: BTreeSet<IncompleteReason>,
}

impl ValueTrace {
    pub fn current(&self, project: &Entity<Project>, cx: &App) -> bool {
        if self.access.current(project, cx) {
            true
        } else {
            self.access.guard.source.active.close();
            false
        }
    }

    pub fn checked<'a>(
        &'a self,
        project: &Entity<Project>,
        cx: &App,
    ) -> Option<(&'a Trace, &'a [Entity<Buffer>])> {
        self.current(project, cx)
            .then_some((&self.trace, &self.buffers))
    }

    pub fn cancelled(&self) -> LocalBoxFuture<'static, ()> {
        self.access.guard.cancelled()
    }
}

impl Project {
    /// Resolve only calls reached from this value. A missing language
    /// service must not take away the existing single-document analysis.
    pub fn trace_values(
        &self,
        buffer: Entity<Buffer>,
        anchor: Anchor,
        direction: Direction,
        cx: &mut Context<Self>,
    ) -> Task<Result<ValueTrace>> {
        let Some(root) = Document::capture(self, &buffer, cx).filter(|_| self.is_local()) else {
            return Task::ready(Err(anyhow::anyhow!(restricted())));
        };
        let snapshot = buffer.read(cx).snapshot();
        if !anchor.is_valid(&snapshot) {
            return Task::ready(Err(anyhow::anyhow!(stale())));
        }
        let offset = anchor.to_offset(&snapshot);
        let oversized = snapshot.len() > BYTES;
        let Some((mut access, routing)) = Access::capture(self, &root, cx) else {
            return Task::ready(Err(anyhow::anyhow!(restricted())));
        };
        cx.spawn(async move |owner, cx| {
            let project = owner.upgrade().context(stale())?;
            let linked = routing.is_some();
            let (mut trace, queries) = cx
                .background_spawn(async move {
                    if linked {
                        graph::trace_with_dispatch(&[snapshot], offset, direction, &[], &[])
                    } else {
                        graph::trace(&snapshot, offset, direction).map(|trace| (trace, Vec::new()))
                    }
                })
                .await?;
            if oversized && trace.incomplete {
                trace.extend_reasons([IncompleteReason::ByteLimit]);
            }
            let mut buffers = vec![buffer];
            let mut registrations = None;
            if let Some(mut scan) = routing
                && !queries.is_empty()
            {
                // Keep the server read-only even between queries while nested
                // documents are being registered and their versions synchronized.
                let read_only = cx
                    .update(|cx| {
                        project
                            .read(cx)
                            .lsp_store()
                            .read(cx)
                            .prevent_workspace_edits(scan.server)
                    })
                    .context(stale())?;
                let deadline = cx.background_executor().timer(DEADLINE);
                let cancelled = access.guard.cancelled();
                let extension = async {
                    let mut pending = queries;
                    for _ in 0..6 {
                        let before =
                            scan.bindings.len() + scan.dispatches.len() + scan.type_bindings.len();
                        for query in pending.drain(..) {
                            if !scan.visited.contains(&query) {
                                // Reaching the exact limit is valid if this round needs no more evidence.
                                if scan.requests >= REQUESTS {
                                    scan.reasons.insert(IncompleteReason::RequestLimit);
                                    break;
                                }
                                scan.visited.push(query.clone());
                                scan.extend(
                                    query,
                                    &mut Session {
                                        access: &mut access,
                                        buffers: &mut buffers,
                                        project: &project,
                                    },
                                    cx,
                                )
                                .await?;
                            }
                        }
                        if scan.bindings.len() + scan.dispatches.len() + scan.type_bindings.len()
                            == before
                        {
                            break;
                        }
                        ensure!(cx.update(|cx| access.current(&project, cx)), "{}", stale());
                        let snapshots = cx.update(|cx| {
                            buffers
                                .iter()
                                .map(|buffer| buffer.read(cx).snapshot())
                                .collect::<Vec<BufferSnapshot>>()
                        });
                        let bindings = scan.bindings.clone();
                        let dispatches = scan.dispatches.clone();
                        let type_bindings = scan.type_bindings.clone();
                        (trace, pending) = cx
                            .background_spawn(async move {
                                graph::trace_with_dispatch_evidence(
                                    &snapshots,
                                    offset,
                                    direction,
                                    &bindings,
                                    &dispatches,
                                    &type_bindings,
                                )
                            })
                            .await?;
                        if pending.is_empty() {
                            break;
                        }
                    }
                    if pending.iter().any(|query| !scan.visited.contains(query)) {
                        scan.reasons.insert(IncompleteReason::TraversalLimit);
                    }
                    anyhow::Ok(())
                };
                let timed_out = futures::select_biased! {
                    _ = cancelled.fuse() => anyhow::bail!(stale()),
                    _ = deadline.fuse() => true,
                    result = extension.fuse() => {result?; false},
                };
                drop(read_only);
                if timed_out {
                    scan.reasons.insert(IncompleteReason::Timeout);
                }
                trace.extend_reasons(scan.reasons);
                if !scan.registrations.is_empty() {
                    // A caller may keep a stale trace for display. Release just
                    // this scan's leases as soon as any input becomes invalid,
                    // even if the picker has not dropped the result yet.
                    let cancelled = access.guard.cancelled();
                    let handles = scan.registrations;
                    registrations = Some(cx.spawn(async move |cx| {
                        cancelled.await;
                        // GPUI drains entity release observers at the end of an
                        // update. An idle editor may not produce a next event.
                        cx.update(|_| drop(handles));
                    }));
                }
            }
            access.manifests.seal();
            let result = ValueTrace {
                trace,
                buffers,
                access,
                _registrations: registrations,
            };
            ensure!(cx.update(|cx| result.current(&project, cx)), "{}", stale());
            Ok(result)
        })
    }
}

fn same_language(left: &LanguageName, right: &LanguageName) -> bool {
    left == right
        || (matches!(left.as_ref(), "TypeScript" | "TSX")
            && matches!(right.as_ref(), "TypeScript" | "TSX"))
}

impl Access {
    fn capture(
        project: &Project,
        root: &Document,
        cx: &mut Context<Project>,
    ) -> Option<(Self, Option<Scan>)> {
        let tree = root.path.worktree_id;
        let trust = TrustedWorktrees::try_get_global(cx)?;
        if !trust.update(cx, |trust, cx| {
            trust.can_trust(&project.worktree_store(), tree, cx)
        }) {
            return None;
        }
        let source = root.buffer.read(cx);
        let language = source.language()?.name();
        let bytes = source.len();
        let java = (language.as_ref() == "Java").then(|| project.java_semantic_state(tree, None));
        let link = project
            .lsp_store()
            .update(cx, |store, cx| {
                let mut servers = Vec::new();
                let mut selected = None;
                for id in store.relevant_server_ids_for_capability_check(&root.buffer, cx) {
                    let server = store.language_server_for_id(id)?;
                    let version = store.current_document_version(root.buffer.read(cx), id)?;
                    if java.is_none_or(
                        |state| matches!(state, JavaSemanticState::Ready(v) if v.server == id),
                    ) && server.is_connected()
                        && server
                            .capabilities()
                            .position_encoding
                            .is_none_or(|value| value == lsp::PositionEncodingKind::UTF16)
                        && store.text_document_capability_matches_for_server(
                            &root.buffer,
                            id,
                            request::GotoDefinition::METHOD,
                            |caps| accepts(OriginKind::Definition, caps.server_capabilities),
                            cx,
                        )
                    {
                        if selected.is_some() {
                            return None;
                        }
                        selected = Some(id);
                    }
                    servers.push(Server {
                        id,
                        instance: Arc::downgrade(&server),
                        version,
                    });
                }
                Some((selected?, servers))
            })
            .filter(|_| bytes <= BYTES);
        let (server, servers) = link.unzip();
        let scan = server.and_then(|server| {
            let snapshot = project.worktree_for_id(tree, cx)?.read(cx).snapshot();
            let store = project.lsp_store();
            let mut pending_documents = Vec::new();
            let mut remaining = BYTES.saturating_sub(bytes);
            let opened = project
                .opened_buffers(cx)
                .into_iter()
                .filter_map(|handle| {
                    let document = handle.read(cx);
                    let path = ProjectPath::from_file(document.file()?.as_ref(), cx);
                    if path.worktree_id != tree {
                        return None;
                    }
                    // Closing the previous picker schedules its last didClose. A
                    // new scan can already see that buffer in its version map.
                    // Keep the identity alive only until this scan resolves it,
                    // without extending the old server registration or trust.
                    if pending_documents.len() < DOCUMENTS - 1
                        && document.len() <= remaining
                        && store
                            .read(cx)
                            .is_value_trace_only(document.remote_id(), server)
                        && !document.is_dirty()
                        && !document.has_conflict()
                    {
                        remaining -= document.len();
                        pending_documents.push(handle.clone());
                    }
                    Some((path, (handle.entity_id(), document.version())))
                })
                .collect();
            Some(Scan {
                server,
                collection: Collection {
                    tree: snapshot,
                    opened,
                    visited: BTreeSet::new(),
                    origins: BTreeMap::new(),
                },
                bindings: Vec::new(),
                catalog: packages::Catalog::default(),
                registrations: Vec::new(),
                _pending_documents: pending_documents,
                dispatches: Vec::new(),
                type_bindings: Vec::new(),
                type_definitions: BTreeMap::new(),
                implementations: BTreeMap::new(),
                visited: Vec::new(),
                requests: 0,
                bytes,
                reasons: BTreeSet::new(),
            })
        });
        let (active, revoked) = async_channel::bounded(1);
        let mut subscriptions =
            project.observe_trace_document(root, &trust, server.into_iter().collect(), &active, cx);
        let manifests = packages::Watch::default();
        if server.is_some() {
            let filenames: &'static [&'static str] = match root.path.path.extension() {
                Some("rs") => &["Cargo.toml"],
                Some("ts" | "tsx") => &["package.json", "tsconfig.json"],
                _ => &[],
            };
            if !filenames.is_empty() {
                subscriptions.push(manifests.subscribe(tree, filenames, active.clone(), cx));
                let active = active.clone();
                let watched = manifests.clone();
                subscriptions.push(cx.observe_global::<settings::SettingsStore>(
                    move |owner, cx| {
                        if !watched.current(owner, cx) {
                            active.close();
                        }
                    },
                ));
            }
        }
        let source = Source {
            owner: cx.weak_entity(),
            file: root.clone(),
            language,
            servers: servers.unwrap_or_default(),
            remote: None,
            java,
            active,
            cancellations: vec![revoked],
            _subscriptions: subscriptions,
        };
        let guard = SymbolTrace {
            source,
            documents: BTreeMap::new(),
            results: Vec::new(),
            gaps: BTreeSet::new(),
        };
        Some((
            Self {
                trust: trust.downgrade(),
                java_revision: java.map(|_| project.java_source_revision(tree)),
                guard,
                server,
                versions: Vec::new(),
                manifests,
            },
            scan,
        ))
    }

    fn current(&self, project: &Entity<Project>, cx: &App) -> bool {
        if TrustedWorktrees::try_get_global(cx).is_none_or(|trust| trust.downgrade() != self.trust)
        {
            return false;
        }
        // Local-only results still carry the revocation subscription, even
        // when no service can prove a cross-file edge.
        let Some(server) = self.server else {
            let source = &self.guard.source;
            return source.owner == project.downgrade()
                && !source.active.is_closed()
                && source.file.current(project.read(cx), cx);
        };
        self.guard.current(project, cx)
            && self.manifests.current(project.read(cx), cx)
            && self.java_revision.is_none_or(|revision| {
                project
                    .read(cx)
                    .java_source_revision(self.guard.source.file.path.worktree_id)
                    == revision
            })
            && self.versions.iter().all(|(buffer, version)| {
                let document = buffer.read(cx);
                document.language().is_some_and(|language| {
                    same_language(&language.name(), &self.guard.source.language)
                }) && project
                    .read(cx)
                    .lsp_store()
                    .read(cx)
                    .is_current_document_version(document, server, *version)
            })
    }
}

impl Scan {
    async fn query(
        &mut self,
        kind: OriginKind,
        buffer: &Entity<Buffer>,
        range: &Range<usize>,
        access: &Access,
        project: &Entity<Project>,
        cx: &mut AsyncApp,
    ) -> Result<Vec<Value>> {
        if self.requests >= REQUESTS {
            self.reasons.insert(IncompleteReason::RequestLimit);
            return Ok(Vec::new());
        }
        let Some(request) = cx.update(|cx| {
            if !access.current(project, cx) {
                return None;
            }
            let owner = project.read(cx);
            let document = Document::capture(owner, buffer, cx)?;
            let store = owner.lsp_store();
            let server = store.read(cx).language_server_for_id(self.server)?;
            let method = match kind {
                OriginKind::Definition => request::GotoDefinition::METHOD,
                OriginKind::Reference => request::References::METHOD,
                OriginKind::Implementation => request::GotoImplementation::METHOD,
                _ => return None,
            };
            if !store.update(cx, |store, cx| {
                store.text_document_capability_matches_for_server(
                    buffer,
                    self.server,
                    method,
                    |caps| accepts(kind, caps.server_capabilities),
                    cx,
                )
            }) {
                return None;
            }
            let uri =
                lsp::Uri::from_file_path(self.collection.tree.absolutize(&document.path.path))
                    .ok()?;
            let position = point_to_lsp(range.start.to_point_utf16(buffer.read(cx)));
            Some(wire::query(kind, &server, &uri, position))
        }) else {
            self.reasons.insert(IncompleteReason::ServiceUnavailable);
            return Ok(Vec::new());
        };
        self.requests += 1;
        let reply = request.await;
        ensure!(cx.update(|cx| access.current(project, cx)), "{}", stale());
        let Reply::Language(_, Ok(payload)) = reply else {
            self.reasons.insert(IncompleteReason::ServiceUnavailable);
            return Ok(Vec::new());
        };
        let mut rows = match payload {
            Value::Null => Vec::new(),
            Value::Array(rows) => rows,
            row => vec![row],
        };
        // A filtered second location must never turn an ambiguous result into
        // proof of a single definition.
        if kind == OriginKind::Definition && rows.len() != 1 {
            self.reasons.insert(if rows.is_empty() {
                IncompleteReason::UnresolvedCall
            } else {
                IncompleteReason::AmbiguousDefinition
            });
            rows.clear();
        } else if rows.len() > REQUESTS {
            self.reasons.insert(IncompleteReason::RequestLimit);
            rows.truncate(REQUESTS);
        }
        Ok(rows)
    }

    async fn extend(
        &mut self,
        query: Query,
        session: &mut Session<'_>,
        cx: &mut AsyncApp,
    ) -> Result<()> {
        let dynamic = matches!(
            query,
            Query::Dispatch { .. } | Query::DispatchReferences { .. }
        );
        let (kind, document, range) = match query {
            Query::Definition {
                document,
                reference,
            }
            | Query::Dispatch {
                document,
                reference,
            } => (OriginKind::Definition, document, reference),
            Query::References {
                document,
                declaration,
            }
            | Query::DispatchReferences {
                document,
                declaration,
            } => (OriginKind::Reference, document, declaration),
        };
        let incoming = kind == OriginKind::Reference;
        let edge = if incoming {
            Edge::Incoming
        } else {
            Edge::Outgoing
        };
        let origin = session.buffers.get(document).cloned().context(stale())?;
        let path = session
            .project
            .read_with(cx, |owner, cx| Document::capture(owner, &origin, cx))
            .context(stale())?
            .path;
        let anchor = Endpoint {
            path,
            document,
            range,
        };
        let targets = self
            .query(
                kind,
                &origin,
                &anchor.range,
                session.access,
                session.project,
                cx,
            )
            .await?;
        for row in targets {
            let Some((target, selection)) = wire::Target::parse(&row, &self.collection.tree) else {
                self.reasons.insert(IncompleteReason::UnresolvedCall);
                continue;
            };
            // Static calls in the current document already use the local index.
            // A virtual call still needs the server's declaration and implementations.
            if target == anchor.path && !dynamic {
                continue;
            }
            let Some(mut endpoint) = self
                .endpoint(&anchor, target, selection, edge, session, cx)
                .await
            else {
                self.reasons.insert(IncompleteReason::UnresolvedCall);
                continue;
            };
            let (caller, declaration) = if incoming {
                let buffer = session
                    .buffers
                    .get(endpoint.document)
                    .cloned()
                    .context(stale())?;
                if dynamic && session.access.guard.source.java.is_some() {
                    // JDT may return the identifier plus the argument list.
                    // Only the syntax tree can narrow it to an exact selector.
                    let snapshot = buffer.read_with(cx, |source, _| source.snapshot());
                    let selection = endpoint.range;
                    let Some(reference) = cx
                        .background_spawn(
                            async move { graph::dispatch_reference(&snapshot, selection) },
                        )
                        .await
                    else {
                        self.reasons.insert(IncompleteReason::UnresolvedCall);
                        continue;
                    };
                    endpoint.range = reference;
                }
                let rows = self
                    .query(
                        OriginKind::Definition,
                        &buffer,
                        &endpoint.range,
                        session.access,
                        session.project,
                        cx,
                    )
                    .await?;
                let Some((destination, span)) = rows
                    .first()
                    .and_then(|row| wire::Target::parse(row, &self.collection.tree))
                else {
                    self.reasons.insert(IncompleteReason::UnresolvedCall);
                    continue;
                };
                // A static reference must resolve to the exact starting method.
                // A virtual one may resolve to an interface instead. In that case
                // only an implementation response can prove the reverse edge.
                let declaration = if dynamic {
                    let Some(declaration) = self
                        .endpoint(&endpoint, destination, span, Edge::Outgoing, session, cx)
                        .await
                    else {
                        self.reasons.insert(IncompleteReason::UnresolvedCall);
                        continue;
                    };
                    declaration
                } else if destination == anchor.path
                    && origin.read_with(cx, |buffer, _| span.offsets(buffer.as_rope()))
                        == Some((anchor.range.start, anchor.range.end))
                {
                    anchor.clone()
                } else {
                    self.reasons.insert(IncompleteReason::UnresolvedCall);
                    continue;
                };
                (endpoint, declaration)
            } else {
                (anchor.clone(), endpoint)
            };
            let binding = Binding {
                caller: caller.document,
                reference: caller.range.clone(),
                callee: declaration.document,
                declaration: declaration.range,
            };
            if dynamic {
                self.link_implementations(
                    &caller,
                    binding,
                    incoming.then_some(&anchor),
                    session,
                    cx,
                )
                .await?;
            } else if !self.bindings.contains(&binding) {
                self.bindings.push(binding);
            }
        }
        Ok(())
    }

    async fn link_implementations(
        &mut self,
        caller: &Endpoint,
        definition: Binding,
        required: Option<&Endpoint>,
        session: &mut Session<'_>,
        cx: &mut AsyncApp,
    ) -> Result<()> {
        // A single declaration can be reached through multiple receivers.
        // Reuse the reply only for this scan, then authorize each caller's edge
        // separately and retain its distinct argument and return slots.
        let key = (
            definition.callee,
            definition.declaration.start,
            definition.declaration.end,
        );
        let targets = if let Some(known) = self.implementations.get(&key) {
            known.clone()
        } else {
            let buffer = session.buffers.get(definition.callee).context(stale())?;
            let rows = self
                .query(
                    OriginKind::Implementation,
                    buffer,
                    &definition.declaration,
                    session.access,
                    session.project,
                    cx,
                )
                .await?;
            let mut targets = Vec::new();
            for row in rows {
                if let Some(target) = wire::Target::parse(&row, &self.collection.tree) {
                    targets.push(target);
                } else {
                    self.reasons.insert(IncompleteReason::UnresolvedCall);
                }
            }
            self.implementations.insert(key, targets.clone());
            targets
        };
        let mut matched = false;
        for (path, selection) in targets {
            // An incoming query must not open the other implementations.
            if required.is_some_and(|required| required.path != path) {
                continue;
            }
            let Some(target) = self
                .endpoint(caller, path, selection, Edge::Outgoing, session, cx)
                .await
            else {
                self.reasons.insert(IncompleteReason::UnresolvedCall);
                continue;
            };
            if required.is_some_and(|required| required.range != target.range) {
                continue;
            }
            let candidate = Dispatch {
                definition: definition.clone(),
                implementation: target.document,
                method: target.range,
            };
            if !self.dispatches.contains(&candidate) {
                if !self.prove_dispatch(caller, &candidate, session, cx).await? {
                    self.reasons.insert(IncompleteReason::UnverifiedType);
                    continue;
                }
                self.dispatches.push(candidate);
            }
            matched = true;
        }
        if !matched {
            self.reasons.insert(IncompleteReason::OpenDispatch);
        }
        Ok(())
    }

    async fn prove_dispatch(
        &mut self,
        caller: &Endpoint,
        candidate: &Dispatch,
        session: &mut Session<'_>,
        cx: &mut AsyncApp,
    ) -> Result<bool> {
        // A proof is scoped to this receiver. Two callers may be able to
        // see the same implementation but different intermediate modules.
        let mut proof = Vec::new();
        let mut visited = BTreeSet::new();
        for _ in 0..=DOCUMENTS {
            ensure!(
                cx.update(|cx| session.access.current(session.project, cx)),
                "{}",
                stale()
            );
            let snapshots = cx.update(|cx| {
                session
                    .buffers
                    .iter()
                    .map(|buffer| buffer.read(cx).snapshot())
                    .collect::<Vec<_>>()
            });
            let queries = cx
                .background_spawn({
                    let candidate = candidate.clone();
                    let proof = proof.clone();
                    async move { graph::dispatch_type_queries(&snapshots, &candidate, &proof) }
                })
                .await?;
            // A parallel generic parent can require its own evidence even
            // when the direct method pair skips the parent lookup.
            if queries.direct_parent
                && let Some(java) = session.access.guard.source.java
            {
                let visible = session.project.read_with(cx, |project, cx| {
                    let path = |document: usize| {
                        let file = session.buffers.get(document)?.read(cx).file()?;
                        Some(ProjectPath::from_file(file.as_ref(), cx))
                    };
                    Some(project.value_call_visible(
                        &path(candidate.implementation)?,
                        &path(candidate.definition.callee)?,
                        Some(java),
                        cx,
                    ))
                });
                if visible != Some(true) {
                    self.reasons
                        .insert(IncompleteReason::InaccessibleDeclaration);
                    return Ok(false);
                }
            }
            if queries.references.is_empty() {
                for edge in proof {
                    if !self.type_bindings.contains(&edge) {
                        self.type_bindings.push(edge);
                    }
                }
                return Ok(true);
            }
            let previous = visited.len();
            for (document, range) in queries.references {
                let key = (document, range.start, range.end);
                if !visited.insert(key) {
                    continue;
                }
                if visited.len() > REQUESTS {
                    self.reasons.insert(IncompleteReason::RequestLimit);
                    return Ok(false);
                }
                let source = session.buffers.get(document).cloned().context(stale())?;
                let path = session
                    .project
                    .read_with(cx, |project, cx| Document::capture(project, &source, cx))
                    .context(stale())?
                    .path;
                let known = Endpoint {
                    document,
                    path,
                    range,
                };
                let binding = if let Some(answer) = self.type_definitions.get(&key) {
                    answer.clone()
                } else {
                    // query rejects ambiguous definitions before path filtering.
                    let rows = self
                        .query(
                            OriginKind::Definition,
                            &source,
                            &known.range,
                            session.access,
                            session.project,
                            cx,
                        )
                        .await?;
                    let answer = rows
                        .first()
                        .and_then(|row| wire::Target::parse(row, &self.collection.tree));
                    self.type_definitions.insert(key, answer.clone());
                    answer
                };
                let Some((target, selection)) = binding else {
                    return Ok(false);
                };
                let Some(parent) = self
                    .endpoint(
                        &known,
                        target,
                        selection,
                        Edge::Type {
                            caller: &caller.path,
                        },
                        session,
                        cx,
                    )
                    .await
                else {
                    return Ok(false);
                };
                proof.push(Binding {
                    caller: document,
                    reference: known.range,
                    callee: parent.document,
                    declaration: parent.range,
                });
            }
            if visited.len() == previous {
                return Ok(false);
            }
        }
        self.reasons.insert(IncompleteReason::TraversalLimit);
        Ok(false)
    }

    async fn endpoint(
        &mut self,
        known: &Endpoint,
        target: ProjectPath,
        selection: wire::Target,
        edge: Edge<'_>,
        session: &mut Session<'_>,
        cx: &mut AsyncApp,
    ) -> Option<Endpoint> {
        let incoming = matches!(edge, Edge::Incoming);
        let (caller, callee, observer) = match edge {
            Edge::Incoming => (&target, &known.path, None),
            Edge::Outgoing => (&known.path, &target, None),
            Edge::Type { caller } => (&known.path, &target, Some(caller)),
        };
        if !session.project.read_with(cx, |owner, cx| {
            let visible =
                |from| owner.value_call_visible(from, callee, session.access.guard.source.java, cx);
            visible(caller) && observer.is_none_or(visible)
        }) {
            self.reasons
                .insert(IncompleteReason::InaccessibleDeclaration);
            return None;
        }
        let permit = if matches!(caller.path.extension(), Some("rs" | "ts" | "tsx")) {
            // Resolve only the directory metadata until the package edge is
            // proven. Never register the target first and filter it afterwards.
            if self
                .snapshot_for(&target, session.access, session.project, cx)
                .await
                .is_none()
                || !session.project.read_with(cx, |owner, cx| {
                    can_inspect_source(owner, &target, false, cx)
                })
            {
                self.reasons
                    .insert(IncompleteReason::InaccessibleDeclaration);
                return None;
            }
            let permit = self.catalog.permit(caller, callee, session, cx).await?;
            // A package import proving a call does not prove a type import.
            // Keep type witnesses within the same package until both
            // the receiver and the child have independent type-level proof.
            if let Some(observer) = observer
                && (!matches!(permit, packages::Permit::Local)
                    || (observer != caller
                        && !matches!(
                            self.catalog.permit(observer, callee, session, cx).await?,
                            packages::Permit::Local
                        )))
            {
                return None;
            }
            permit
        } else {
            packages::Permit::Local
        };
        if !incoming
            && !permit
                .accepts(session.buffers.get(known.document)?, &known.range, cx)
                .await
        {
            return None;
        }
        let (document, range) = self
            .document(&target, selection, incoming.then_some(&permit), session, cx)
            .await?;
        Some(Endpoint {
            path: target,
            document,
            range,
        })
    }

    async fn snapshot_for(
        &self,
        path: &ProjectPath,
        access: &Access,
        project: &Entity<Project>,
        cx: &mut AsyncApp,
    ) -> Option<worktree::Snapshot> {
        let mut snapshot = self.collection.tree.clone();
        if snapshot.entry_for_path(&path.path).is_some() {
            return Some(snapshot);
        }
        // A second edge may share a directory that the first one just
        // discovered. Never refresh a previously known file to mask edits.
        let original = path
            .path
            .ancestors()
            .skip(1)
            .find_map(|part| snapshot.entry_for_path(part))?;
        if !original.kind.is_unloaded() {
            return None;
        }
        let directory = original.path.clone();
        let id = original.id;
        let mut previous = None;
        for _ in 0..24 {
            let tree =
                project.read_with(cx, |owner, cx| owner.worktree_for_id(path.worktree_id, cx))?;
            snapshot = tree.read_with(cx, |tree, _| tree.snapshot());
            if !cx.update(|cx| access.current(project, cx))
                || snapshot.entry_for_path(&directory)?.id != id
            {
                return None;
            }
            if snapshot.entry_for_path(&path.path).is_some() {
                return Some(snapshot);
            }
            let next = project.read_with(cx, |owner, cx| {
                crate::symbol_index::pending_source_directory(owner, path, cx)
            })?;
            if previous == Some(next) {
                return None;
            }
            previous = Some(next);
            tree.update(cx, |tree, cx| tree.expand_entry(next, cx))?
                .await
                .log_err()?;
        }
        None
    }

    async fn document(
        &mut self,
        path: &ProjectPath,
        target: wire::Target,
        incoming: Option<&packages::Permit>,
        session: &mut Session<'_>,
        cx: &mut AsyncApp,
    ) -> Option<(usize, Range<usize>)> {
        let access = &mut *session.access;
        let buffers = &mut *session.buffers;
        let project = session.project;
        if !cx.update(|cx| access.current(project, cx)) {
            return None;
        }
        if let Some(doc) = access.guard.documents.get(path).or_else(|| {
            (access.guard.source.file.path == *path).then_some(&access.guard.source.file)
        }) {
            let index = buffers.iter().position(|buffer| buffer == &doc.buffer)?;
            let (start, end) = doc
                .buffer
                .read_with(cx, |buffer, _| target.offsets(buffer.as_rope()))?;
            if let Some(permit) = incoming
                && !permit.accepts(&doc.buffer, &(start..end), cx).await
            {
                return None;
            }
            return Some((index, start..end));
        }
        if self.collection.visited.len() >= DOCUMENTS - 1 {
            self.reasons.insert(IncompleteReason::DocumentLimit);
            return None;
        }
        if !self.collection.visited.insert(path.clone()) {
            return None;
        }
        let tree = self.snapshot_for(path, access, project, cx).await?;
        let remaining = BYTES.saturating_sub(self.bytes);
        let size = usize::try_from(tree.entry_for_path(&path.path)?.size).ok()?;
        if size > remaining {
            self.reasons.insert(IncompleteReason::ByteLimit);
            return None;
        }
        // An incoming reference can fail the import check only after the
        // caller is read. That read must count even if it is never registered.
        self.bytes += size;
        let (document, locations) = self
            .collection
            .resolve(&access.guard, &tree, path, vec![target], cx)
            .await?;
        let &(start, end) = locations.first()?;
        let buffer = &document.buffer;
        let length = buffer.read_with(cx, |buffer, _| buffer.len());
        if length > remaining {
            self.reasons.insert(IncompleteReason::ByteLimit);
            self.bytes = BYTES;
            return None;
        }
        self.bytes += length.saturating_sub(size);
        // A reference response points at a previously unknown caller. Its
        // import can only be checked after reading the allowed caller, but
        // still before exposing any text to the selected language server.
        if let Some(permit) = incoming
            && !permit.accepts(buffer, &(start..end), cx).await
        {
            return None;
        }
        let mut registration = None;
        // An unopened target becomes eligible for the next definition request
        // only after the same server knows this exact text version.
        for attempt in 0..=6 {
            let ready = cx.update(|cx| {
                let owner = project.read(cx);
                if !access.current(project, cx) || !document.current(owner, cx) {
                    return None;
                }
                let source = buffer.read(cx);
                if source.len() != length {
                    return None;
                }
                let Some(language) = source.language() else {
                    return Some(None);
                };
                if !same_language(&language.name(), &access.guard.source.language) {
                    return None;
                }
                if registration.is_none() {
                    registration = Some(owner.lsp_store().update(cx, |store, cx| {
                        store.register_value_trace_buffer(buffer, self.server, cx)
                    })?);
                }
                Some(
                    project
                        .read(cx)
                        .lsp_store()
                        .read(cx)
                        .current_document_version(buffer.read(cx), self.server),
                )
            })?;
            if let Some(version) = ready {
                let trust = cx.update(|cx| TrustedWorktrees::try_get_global(cx))?;
                let subscriptions = project.update(cx, |owner, cx| {
                    owner.observe_trace_document(
                        &document,
                        &trust,
                        vec![self.server],
                        &access.guard.source.active,
                        cx,
                    )
                });
                access.guard.source._subscriptions.extend(subscriptions);
                let index = buffers.len();
                buffers.push(buffer.clone());
                self.registrations.push(registration?);
                access.versions.push((buffer.clone(), version));
                access.guard.documents.insert(path.clone(), document);
                return Some((index, start..end));
            }
            if attempt < 6 {
                cx.background_executor()
                    .timer(Duration::from_millis(5 << attempt))
                    .await;
            }
        }
        None
    }
}

impl Project {
    fn value_call_visible(
        &self,
        caller: &ProjectPath,
        callee: &ProjectPath,
        java: Option<JavaSemanticState>,
        cx: &App,
    ) -> bool {
        if !self.is_local()
            || caller.worktree_id != callee.worktree_id
            || self.is_shared()
            || self.is_disconnected(cx)
        {
            return false;
        }
        let extension = caller.path.extension();
        if extension != callee.path.extension()
            && !(matches!(extension, Some("ts" | "tsx"))
                && matches!(callee.path.extension(), Some("ts" | "tsx")))
        {
            return false;
        }
        match java {
            None => matches!(extension, Some("rs" | "ts" | "tsx")),
            Some(JavaSemanticState::Ready(version))
                if extension == Some("java")
                    && self.java_semantic_state(caller.worktree_id, Some(version.server))
                        == JavaSemanticState::Ready(version) =>
            {
                let owner = self
                    .java_project(caller.worktree_id)
                    .and_then(|state| state.snapshot());
                let Some(model) = owner else {
                    return false;
                };
                let Some(from) = self.absolute_path(caller, cx) else {
                    return false;
                };
                let Some(to) = self.absolute_path(callee, cx) else {
                    return false;
                };
                model.permits_value_flow(&from, &to)
            }
            _ => false,
        }
    }
}
