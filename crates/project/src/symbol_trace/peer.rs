use super::*;
use crate::{
    LspStore, java_project::source::checked_offset, symbol_index::can_inspect_worktree_source,
    worktree_store::WorktreeStoreEvent,
};
use client::{TypedEnvelope, proto};
use proto::{
    GetSymbolOrigins, GetSymbolOriginsResponse, SymbolTraceDocument, SymbolTraceLocation,
    symbol_trace_location::Kind,
};
use rpc::AnyProtoClient;
use std::cell::Cell;

const PROTOCOL: u32 = 1;

pub(super) struct Remote {
    pub server: LanguageServerId,
    session: u64,
    connection: EntityId,
}

impl Remote {
    pub fn current(&self, project: &Project, buffer: &Entity<Buffer>, cx: &App) -> bool {
        project
            .remote_client()
            .is_some_and(|remote| remote.entity_id() == self.connection)
            && project.remote_connection_state(cx) == Some(remote::ConnectionState::Connected)
            && negotiated(project.lsp_store().read(cx), buffer, cx)
                == Some((self.server, self.session))
    }
}

pub(super) fn negotiated(
    store: &LspStore,
    buffer: &Entity<Buffer>,
    cx: &App,
) -> Option<(LanguageServerId, u64)> {
    let ids = store.relevant_server_ids_for_capability_check(buffer, cx);
    let mut servers = ids.into_iter().filter_map(|id| {
        store
            .remote_trace_sessions
            .get(&id)
            .map(|session| (id, *session))
    });
    let selected = servers.next()?;
    servers.next().is_none().then_some(selected)
}

// Headless projects have no Java import model to certify generated source roots.
fn allowed_path(path: &ProjectPath) -> bool {
    !path
        .path
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("java"))
        && !path.path.components().any(|part| {
            matches!(
                part,
                "target" | "generated" | "generated-sources" | "build" | "out"
            )
        })
}

pub(super) fn document(buffer: &Buffer, path: &ProjectPath) -> SymbolTraceDocument {
    SymbolTraceDocument {
        revision: Some(proto::BufferVersion {
            id: buffer.remote_id().to_proto(),
            version: language::proto::serialize_version(&buffer.version()),
        }),
        worktree_id: path.worktree_id.to_proto(),
        path: path.path.as_unix_str().to_owned(),
    }
}

fn point(position: lsp::Position) -> proto::PointUtf16 {
    proto::PointUtf16 {
        row: position.line,
        column: position.character,
    }
}

fn position(point: proto::PointUtf16) -> lsp::Position {
    lsp::Position::new(point.row, point.column)
}

pub(super) struct Batch {
    pub gaps: BTreeSet<TraceGap>,
    pub rows: Vec<(OriginKind, ProjectPath, wire::Target)>,
}

pub(super) fn request(
    project: &Project,
    source: &Document,
    cursor: lsp::Position,
    cx: &App,
) -> Result<(Remote, LocalBoxFuture<'static, Reply>)> {
    ensure!(allowed_path(&source.path), TraceGap::RemoteVersion);
    let store = project.lsp_store();
    let store = store.read(cx);
    let (server, session) = negotiated(store, &source.buffer, cx).ok_or(TraceGap::RemoteVersion)?;
    let remote = Remote {
        server,
        session,
        connection: project
            .remote_client()
            .ok_or(TraceGap::RemoteVersion)?
            .entity_id(),
    };
    let (client, project_id) = store.upstream_client().ok_or(TraceGap::RemoteVersion)?;
    ensure!(
        !client.is_via_collab() && project_id == proto::REMOTE_SERVER_PROJECT_ID,
        TraceGap::RemoteVersion
    );
    let source_document = document(source.buffer.read(cx), &source.path);
    let mut expected = BTreeMap::from([(
        source.buffer.read(cx).remote_id().to_proto(),
        (source.path.clone(), source_document.clone()),
    )]);
    let mut request = GetSymbolOrigins {
        project_id,
        protocol: PROTOCOL,
        server_id: server.to_proto(),
        session,
        position: Some(point(cursor)),
        source: Some(source_document.clone()),
        targets: vec![],
    };
    for handle in project.opened_buffers(cx) {
        if expected.len() >= MAX_FILES {
            break;
        }
        if handle != source.buffer
            && let Some(target) = Document::capture(project, &handle, cx)
            && target.path.worktree_id == source.path.worktree_id
            && allowed_path(&target.path)
        {
            let buffer = handle.read(cx);
            let revision = document(buffer, &target.path);
            expected.insert(
                buffer.remote_id().to_proto(),
                (target.path, revision.clone()),
            );
            request.targets.push(revision);
        }
    }
    let task = async move {
        let response = client
            .request(request)
            .await
            .map_err(|_| TraceGap::RemoteVersion)?;
        if response.protocol != PROTOCOL
            || response.session != session
            || response.server_id != server.to_proto()
            || response.source.as_ref() != Some(&source_document)
            || response.documents.len() > MAX_FILES
            || response.locations.len() > MAX_RESULTS
        {
            return Err(TraceGap::RemoteVersion);
        }
        let mut gaps = BTreeSet::new();
        for (present, gap) in [
            (response.filtered, TraceGap::Filtered),
            (response.limit, TraceGap::Limit),
            (response.timeout, TraceGap::Timeout),
            (response.unavailable, TraceGap::Unavailable),
            (response.missing_version, TraceGap::RemoteVersion),
        ] {
            if present {
                gaps.insert(gap);
            }
        }
        let mut checked = BTreeSet::new();
        for proof in response.documents {
            let id = proof.revision.as_ref().ok_or(TraceGap::RemoteVersion)?.id;
            if !checked.insert(id)
                || !expected
                    .get(&id)
                    .is_some_and(|(_, wanted)| *wanted == proof)
            {
                return Err(TraceGap::RemoteVersion);
            }
        }
        let mut rows = vec![];
        for location in response.locations {
            let id = location.buffer_id;
            if !checked.contains(&id) {
                return Err(TraceGap::RemoteVersion);
            }
            let (path, _) = expected.get(&id).ok_or(TraceGap::RemoteVersion)?;
            let kind = match location.kind() {
                Kind::Definition => OriginKind::Definition,
                Kind::Implementation => OriginKind::Implementation,
                Kind::TypeDefinition => OriginKind::TypeDefinition,
                Kind::Reference => OriginKind::Reference,
                Kind::Unknown => return Err(TraceGap::RemoteVersion),
            };
            let selection = lsp::Range::new(
                position(location.start.ok_or(TraceGap::Filtered)?),
                position(location.end.ok_or(TraceGap::Filtered)?),
            );
            rows.push((
                kind,
                path.clone(),
                wire::Target {
                    selection,
                    extent: selection,
                },
            ));
        }
        Ok(Batch { gaps, rows })
    };
    Ok((
        remote,
        async move { Reply::Remote(task.await) }.boxed_local(),
    ))
}

/// Only a headless direct connection registers this method. Shared-project
/// guests are never routed to it, even when the same server supports navigation.
pub fn register_remote_symbol_origins(
    store: &Entity<LspStore>,
    session: &AnyProtoClient,
    cx: &mut App,
) {
    store.update(cx, |store, _| {
        store.symbol_trace_session = Some(rand::random::<u64>().max(1))
    });
    session.add_entity_request_handler(serve);
}

pub(super) fn inspect(
    store: &LspStore,
    claim: &SymbolTraceDocument,
    cx: &App,
) -> Option<(ProjectPath, Entity<Buffer>)> {
    let id = text::BufferId::new(claim.revision.as_ref()?.id).ok()?;
    let buffers = store.buffer_store();
    let buffers = buffers.read(cx);
    let handle = buffers.buffer_shared_with_peer(proto::REMOTE_SERVER_PEER_ID, id)?;
    let buffer = handle.read(cx);
    let file = buffer.file()?;
    let path = ProjectPath::from_file(file.as_ref(), cx);
    if file.is_private()
        || buffer.has_conflict()
        || !file.disk_state().exists()
        || !allowed_path(&path)
        || !can_inspect_worktree_source(&store.worktree_store(), &path, false, cx)
        || document(buffer, &path) != *claim
    {
        return None;
    }
    Some((path, handle))
}

fn direct_session(store: &LspStore, project_id: u64, session: u64) -> bool {
    store.symbol_trace_session == Some(session)
        && project_id == proto::REMOTE_SERVER_PROJECT_ID
        && store
            .downstream_client()
            .is_some_and(|(client, project)| !client.is_via_collab() && project == project_id)
}

async fn serve(
    host: Entity<LspStore>,
    envelope: TypedEnvelope<GetSymbolOrigins>,
    mut cx: AsyncApp,
) -> Result<GetSymbolOriginsResponse> {
    ensure!(
        envelope.sender_id == proto::REMOTE_SERVER_PEER_ID && envelope.original_sender_id.is_none(),
        "{}",
        restricted()
    );
    let request = envelope.payload;
    ensure!(
        request.protocol == PROTOCOL && request.targets.len() < MAX_FILES,
        TraceGap::RemoteVersion
    );
    let source = request.source.context(stale())?;
    let cursor = position(request.position.context(stale())?);
    let server_id = LanguageServerId::from_proto(request.server_id);
    let pending = host.update(&mut cx, |store, cx| {
        ensure!(
            direct_session(store, request.project_id, request.session),
            TraceGap::RemoteVersion
        );
        let (path, buffer) = inspect(store, &source, cx).context(restricted())?;
        let trees = store.worktree_store();
        let trust = TrustedWorktrees::try_get_global(cx).context(restricted())?;
        ensure!(
            trust.update(cx, |trust, cx| trust.can_trust(
                &trees,
                path.worktree_id,
                cx
            )),
            "{}",
            restricted()
        );
        let tree = trees
            .read(cx)
            .worktree_for_id(path.worktree_id, cx)
            .context(stale())?
            .read(cx)
            .snapshot();
        let server = store.language_server_for_id(server_id).context(stale())?;
        let version = store
            .current_document_version(buffer.read(cx), server_id)
            .context(stale())?;
        ensure!(
            store
                .relevant_server_ids_for_capability_check(&buffer, cx)
                .contains(&server_id)
                && server.is_connected()
                && server
                    .capabilities()
                    .position_encoding
                    .is_none_or(|encoding| encoding == lsp::PositionEncodingKind::UTF16)
                && checked_offset(buffer.read(cx).as_text_snapshot().as_rope(), cursor).is_some(),
            "{}",
            stale()
        );
        let targets = request
            .targets
            .iter()
            .filter_map(|claim| {
                let (path, handle) = inspect(store, claim, cx)?;
                if path.worktree_id != tree.id() {
                    return None;
                }
                let version = store.current_document_version(handle.read(cx), server_id)?;
                Some((claim.clone(), handle.entity_id(), version))
            })
            .collect::<Vec<_>>();
        let guard = store.prevent_workspace_edits(server_id).context(stale())?;
        let active = Rc::new(Cell::new(true));
        let watchers = (
            cx.subscribe(&trust, {
                let active = active.clone();
                let owner = trees.downgrade();
                move |_, _, event, _| {
                    if let TrustedWorktreesEvent::Restricted(project, _) = event
                        && *project == owner
                    {
                        active.set(false);
                    }
                }
            }),
            cx.subscribe(&trees, {
                let active = active.clone();
                let tree_id = path.worktree_id;
                move |_, _, event, _| {
                    use WorktreeStoreEvent::*;
                    if matches!(event, WorktreeAdded(_) | WorktreeRemoved(..))
                        || matches!(event, WorktreeUpdatedEntries(id, _) if *id == tree_id)
                    {
                        active.set(false);
                    }
                }
            }),
            cx.observe_global::<SettingsStore>({
                let active = active.clone();
                move |_, _| active.set(false)
            }),
        );
        let uri = lsp::Uri::from_file_path(tree.absolutize(&path.path))
            .ok()
            .context(stale())?;
        let work = FuturesUnordered::new();
        enqueue(store, &buffer, &server, &uri, cursor, &work, cx);
        ensure!(!work.is_empty(), TraceGap::Unavailable);
        anyhow::Ok((
            tree, server, buffer, version, targets, work, guard, active, watchers,
        ))
    })?;
    let (tree, server, source_buffer, version, targets, mut work, _guard, active, _watchers) =
        pending;
    let mut replies = Vec::new();
    while let Some(reply) = work.next().await {
        replies.push(reply);
    }
    host.read_with(&cx, |store, cx| {
        let connected = store
            .language_server_for_id(server_id)
            .is_some_and(|current| current.is_connected() && Arc::ptr_eq(&current, &server));
        ensure!(
            active.get() && connected && direct_session(store, request.project_id, request.session),
            "{}",
            stale()
        );
        let (source_path, buffer) = inspect(store, &source, cx).context(stale())?;
        ensure!(
            buffer == source_buffer
                && store.is_current_document_version(buffer.read(cx), server_id, version),
            "{}",
            stale()
        );
        let mut response = GetSymbolOriginsResponse {
            protocol: PROTOCOL,
            server_id: server_id.to_proto(),
            session: request.session,
            source: Some(document(buffer.read(cx), &source_path)),
            ..Default::default()
        };
        let mut documents = BTreeMap::from([(source_path, buffer)]);
        for (claim, id, version) in targets {
            if let Some((path, target)) = inspect(store, &claim, cx)
                && target.entity_id() == id
                && store.is_current_document_version(target.read(cx), server_id, version)
            {
                documents.insert(path, target);
            }
        }
        let mut visited = BTreeSet::new();
        for reply in replies {
            let Reply::Language(kind, outcome) = reply else {
                continue;
            };
            let payload = match outcome {
                Err(TraceGap::Timeout) => {
                    response.timeout = true;
                    continue;
                }
                Err(_) => {
                    response.unavailable = true;
                    continue;
                }
                Ok(Value::Null) => continue,
                Ok(Value::Array(values)) => values,
                Ok(value) => vec![value],
            };
            if payload.len() > MAX_RESULTS {
                response.limit = true;
            }
            for value in payload.into_iter().take(MAX_RESULTS) {
                if response.locations.len() >= MAX_RESULTS {
                    response.limit = true;
                    break;
                }
                let Some((path, target)) = wire::Target::parse(&value, &tree) else {
                    response.filtered = true;
                    continue;
                };
                let Some(buffer) = documents.get(&path) else {
                    response.missing_version = true;
                    continue;
                };
                let buffer = buffer.read(cx);
                let selection = target.selection;
                if target
                    .offsets(buffer.as_text_snapshot().as_rope())
                    .is_none()
                {
                    response.filtered = true;
                    continue;
                }
                if visited.insert(buffer.remote_id()) {
                    response.documents.push(document(buffer, &path));
                }
                response.locations.push(SymbolTraceLocation {
                    buffer_id: buffer.remote_id().to_proto(),
                    start: Some(point(selection.start)),
                    end: Some(point(selection.end)),
                    kind: match kind {
                        OriginKind::Definition => Kind::Definition,
                        OriginKind::TypeDefinition => Kind::TypeDefinition,
                        OriginKind::Implementation => Kind::Implementation,
                        OriginKind::Reference => Kind::Reference,
                        OriginKind::Contribution => continue,
                    } as i32,
                });
            }
        }
        Ok(response)
    })
}
