mod peer;
pub use peer::register_remote_symbol_origins;
#[cfg(test)]
mod tests;
pub mod value_flow;
pub(super) mod wire;

use crate::{
    Event, Location, Project, ProjectPath,
    java_project::JavaSemanticState,
    symbol_index::can_inspect_source,
    trusted_worktrees::{TrustedWorktrees, TrustedWorktreesEvent},
};
use anyhow::{Context as _, Result, ensure};
use futures::{FutureExt as _, StreamExt as _, future::LocalBoxFuture, stream::FuturesUnordered};
use gpui::{
    App, AppContext as _, AsyncApp, Context, Entity, EntityId, Global, Subscription, Task,
    WeakEntity,
};
use language::{Buffer, LanguageName, ToPointUtf16 as _, point_to_lsp};
use lsp::{
    LanguageServerId,
    request::{self, Request as _},
};
use serde_json::Value;
use settings::SettingsStore;
use std::{
    collections::{BTreeMap, BTreeSet},
    rc::{Rc, Weak},
    sync::Arc,
    time::Duration,
};
use text::Anchor;

const MAX_RESULTS: usize = 1024;
const MAX_FILES: usize = 64;
const MAX_PROVIDERS: usize = 8;
const LIMIT: Duration = Duration::from_secs(6);

/// An immutable view of just the selected document. Providers never receive
/// project, filesystem, editor, RPC or mutable buffer handles.
pub struct SymbolSnapshot {
    pub path: ProjectPath,
    pub version: clock::Global,
    pub language: LanguageName,
    pub position: lsp::Position,
    pub text: text::Rope,
}

/// A contribution must refer to a specific revision of an already open document.
/// Positions are zero-based UTF-16. The host does not open provider-supplied paths.
pub struct SymbolContribution {
    pub path: ProjectPath,
    pub version: clock::Global,
    pub range: lsp::Range,
}

pub trait SymbolOriginProvider: Send + Sync + 'static {
    fn origins(&self, source: &SymbolSnapshot) -> Result<Vec<SymbolContribution>>;
}

/// Dropping the registration retires any evidence issued by this provider.
#[must_use]
pub struct OriginRegistration {
    entry: Rc<Provider>,
}

impl Drop for OriginRegistration {
    fn drop(&mut self) {
        self.entry.active.close();
    }
}

struct Provider {
    active: async_channel::Sender<()>,
    cancelled: async_channel::Receiver<()>,
    project: WeakEntity<Project>,
    language: LanguageName,
    callback: Arc<dyn SymbolOriginProvider>,
}

#[derive(Default)]
struct Providers(Vec<Weak<Provider>>);
impl Global for Providers {}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum OriginKind {
    Definition,
    TypeDefinition,
    Implementation,
    Reference,
    Contribution,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum TraceGap {
    Unavailable,
    Filtered,
    Limit,
    Timeout,
    RemoteVersion,
}

pub struct SymbolOrigin {
    pub location: Location,
    pub kinds: BTreeSet<OriginKind>,
}

pub struct SymbolTrace {
    source: Source,
    documents: BTreeMap<ProjectPath, Document>,
    results: Vec<SymbolOrigin>,
    gaps: BTreeSet<TraceGap>,
}

fn stale() -> &'static str {
    i18n::t("Symbol locations changed. Trace the symbol again.")
}

fn restricted() -> &'static str {
    i18n::t("Symbol tracing requires a visible file in a trusted, unshared worktree.")
}

impl std::fmt::Display for TraceGap {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::RemoteVersion => {
                i18n::t("Remote symbol versions are unavailable. Use Go to Definition.")
            }
            Self::Limit => i18n::t("Symbol trace limit reached."),
            Self::Filtered => i18n::t("Unverified symbol locations were omitted."),
            Self::Timeout => i18n::t("Symbol tracing timed out."),
            Self::Unavailable => i18n::t("A symbol provider is unavailable. Use Go to Definition."),
        })
    }
}

impl std::error::Error for TraceGap {}

#[derive(Clone, PartialEq)]
pub(super) struct Document {
    pub(super) buffer: Entity<Buffer>,
    pub(super) path: ProjectPath,
    pub(super) entry: worktree::Entry,
    disk: language::DiskState,
    version: clock::Global,
}

impl Document {
    pub(super) fn capture(project: &Project, handle: &Entity<Buffer>, cx: &App) -> Option<Self> {
        let buffer = handle.read(cx);
        let file = buffer.file()?;
        let path = ProjectPath::from_file(file.as_ref(), cx);
        if !can_inspect_source(project, &path, false, cx)
            || file.is_private()
            || !file.disk_state().exists()
            || buffer.has_conflict()
            || project.get_open_buffer(&path, cx).as_ref() != Some(handle)
        {
            return None;
        }
        Some(Self {
            buffer: handle.clone(),
            entry: project.entry_for_path(&path, cx)?.clone(),
            path,
            disk: file.disk_state(),
            version: buffer.version(),
        })
    }

    pub(super) fn current(&self, project: &Project, cx: &App) -> bool {
        Self::capture(project, &self.buffer, cx).as_ref() == Some(self)
    }
}

struct Server {
    id: LanguageServerId,
    instance: std::sync::Weak<lsp::LanguageServer>,
    version: i32,
}

struct Source {
    owner: WeakEntity<Project>,
    file: Document,
    language: LanguageName,
    servers: Vec<Server>,
    remote: Option<peer::Remote>,
    java: Option<JavaSemanticState>,
    active: async_channel::Sender<()>,
    cancellations: Vec<async_channel::Receiver<()>>,
    _subscriptions: Vec<Subscription>,
}

impl Drop for Source {
    fn drop(&mut self) {
        self.active.close();
    }
}

impl Source {
    fn current(&self, project: &Project, cx: &App) -> bool {
        if self
            .cancellations
            .iter()
            .any(async_channel::Receiver::is_closed)
            || self.remote.as_ref().map_or_else(
                || !project.is_local(),
                |remote| !remote.current(project, &self.file.buffer, cx),
            )
            || !self.file.current(project, cx)
            || self.java.is_some_and(|state| {
                project.java_semantic_state(self.file.path.worktree_id, None) != state
            })
        {
            return false;
        }
        let document = self.file.buffer.read(cx);
        let store = project.lsp_store();
        let store = store.read(cx);
        let ids = store.relevant_server_ids_for_capability_check(&self.file.buffer, cx);
        document
            .language()
            .is_some_and(|language| language.name() == self.language)
            && (self.remote.is_some() || ids.len() == self.servers.len())
            && self.servers.iter().all(|binding| {
                ids.contains(&binding.id)
                    && store
                        .language_server_for_id(binding.id)
                        .is_some_and(|server| {
                            server.is_connected()
                                && binding.instance.ptr_eq(&Arc::downgrade(&server))
                        })
                    && store.is_current_document_version(document, binding.id, binding.version)
            })
    }
}

impl SymbolTrace {
    pub fn current(&self, project: &Entity<Project>, cx: &App) -> bool {
        self.source.owner == project.downgrade()
            && self.source.current(project.read(cx), cx)
            && self
                .documents
                .values()
                .all(|file| file.current(project.read(cx), cx))
    }

    pub fn origins(&self, project: &Entity<Project>, cx: &App) -> Result<&[SymbolOrigin]> {
        ensure!(self.current(project, cx), "{}", stale());
        Ok(&self.results)
    }

    /// Allows a picker to dismiss immediately on revocation or deregistration,
    /// including when a provider is idle and emits no project events.
    pub fn cancelled(&self) -> LocalBoxFuture<'static, ()> {
        let mut cancellations = self
            .source
            .cancellations
            .iter()
            .cloned()
            .map(|receiver| async move { receiver.recv().await })
            .collect::<FuturesUnordered<_>>();
        async move {
            cancellations.next().await;
        }
        .boxed_local()
    }

    pub fn gaps(&self) -> &BTreeSet<TraceGap> {
        &self.gaps
    }
}

enum Reply {
    Language(OriginKind, Result<Value, TraceGap>),
    Remote(Result<peer::Batch, TraceGap>),
    Provider(Result<Vec<SymbolContribution>, TraceGap>),
}

fn accepts(kind: OriginKind, capabilities: &lsp::ServerCapabilities) -> bool {
    match kind {
        OriginKind::Definition => !matches!(
            capabilities.definition_provider,
            None | Some(lsp::OneOf::Left(false))
        ),
        OriginKind::TypeDefinition => !matches!(
            capabilities.type_definition_provider,
            None | Some(lsp::TypeDefinitionProviderCapability::Simple(false))
        ),
        OriginKind::Implementation => !matches!(
            capabilities.implementation_provider,
            None | Some(lsp::ImplementationProviderCapability::Simple(false))
        ),
        OriginKind::Reference => !matches!(
            capabilities.references_provider,
            None | Some(lsp::OneOf::Left(false))
        ),
        OriginKind::Contribution => false,
    }
}

fn enqueue(
    store: &crate::LspStore,
    buffer: &Entity<Buffer>,
    server: &lsp::LanguageServer,
    uri: &lsp::Uri,
    position: lsp::Position,
    work: &FuturesUnordered<LocalBoxFuture<'static, Reply>>,
    cx: &mut App,
) {
    let id = server.server_id();
    for (kind, method) in [
        (OriginKind::Definition, request::GotoDefinition::METHOD),
        (
            OriginKind::TypeDefinition,
            request::GotoTypeDefinition::METHOD,
        ),
        (
            OriginKind::Implementation,
            request::GotoImplementation::METHOD,
        ),
        (OriginKind::Reference, request::References::METHOD),
    ] {
        if store.text_document_capability_matches_for_server(
            buffer,
            id,
            method,
            |capabilities| accepts(kind, capabilities.server_capabilities),
            cx,
        ) {
            work.push(wire::query(kind, server, uri, position));
        }
    }
}

impl Project {
    /// Registration is scoped to this project and language. The callback runs
    /// on a worker and can only submit versioned candidate locations.
    pub fn register_symbol_origin_provider(
        &self,
        language: LanguageName,
        provider: Arc<dyn SymbolOriginProvider>,
        cx: &mut Context<Self>,
    ) -> OriginRegistration {
        let (active, cancelled) = async_channel::bounded(1);
        let entry = Rc::new(Provider {
            active,
            cancelled,
            project: cx.weak_entity(),
            language,
            callback: provider,
        });
        let registry = cx.default_global::<Providers>();
        registry.0.retain(|item| item.strong_count() != 0);
        registry.0.push(Rc::downgrade(&entry));
        OriginRegistration { entry }
    }

    pub fn trace_symbol_origins(
        &mut self,
        buffer: Entity<Buffer>,
        anchor: Anchor,
        cx: &mut Context<Self>,
    ) -> Task<Result<SymbolTrace>> {
        match self.start_symbol_trace(buffer, anchor, cx) {
            Ok(task) => task,
            Err(error) => Task::ready(Err(error)),
        }
    }

    fn observe_trace_document(
        &self,
        file: &Document,
        trust: &Entity<crate::trusted_worktrees::TrustedWorktreesStore>,
        ids: Vec<LanguageServerId>,
        active: &async_channel::Sender<()>,
        cx: &mut Context<Self>,
    ) -> Vec<Subscription> {
        let store = self.worktree_store();
        let tree = file.path.worktree_id;
        let source_id = file.buffer.read(cx).remote_id();
        vec![
            cx.subscribe(trust, {
                let active = active.clone();
                let owner = store.downgrade();
                move |_, _, event, _| {
                    if matches!(event, TrustedWorktreesEvent::Restricted(project, _) if *project == owner) {
                        active.close();
                    }
                }
            }),
            cx.subscribe(&cx.entity(), {
                let active = active.clone();
                let source = file.clone();
                move |project, _, event: &Event, cx| {
                    let invalid = match event {
                        Event::Closed | Event::DisconnectedFromHost
                        | Event::DisconnectedFromRemote { .. } | Event::RemoteIdChanged(_)
                        | Event::WorktreeAdded(_) | Event::WorktreeRemoved(_)
                        | Event::WorktreePathsChanged { .. } => true,
                        Event::WorktreeUpdatedEntries(id, _) if *id == tree => !source.current(project, cx),
                        Event::DeletedEntry(id, entry) => *id == tree && *entry == source.entry.id,
                        Event::BufferEdited { buffer_id, .. } => *buffer_id == source_id,
                        Event::LanguageServerRemoved(id) => ids.contains(id),
                        _ => false,
                    };
                    if invalid {
                        active.close();
                    }
                }
            }),
            cx.subscribe(&file.buffer, {
                let active = active.clone();
                move |_, _, event: &language::BufferEvent, _| {
                    if matches!(event, language::BufferEvent::FileHandleChanged
                        | language::BufferEvent::LanguageChanged(_)
                        | language::BufferEvent::ReloadNeeded) {
                        active.close();
                    }
                }
            }),
            cx.observe_global::<SettingsStore>({
                let active = active.clone();
                move |_, _| { active.close(); }
            }),
        ]
    }

    fn start_symbol_trace(
        &mut self,
        buffer: Entity<Buffer>,
        anchor: Anchor,
        cx: &mut Context<Self>,
    ) -> Result<Task<Result<SymbolTrace>>> {
        ensure!(
            !self.is_shared() && !self.is_disconnected(cx),
            "{}",
            restricted()
        );

        let file = Document::capture(self, &buffer, cx).context(restricted())?;
        let tree = file.path.worktree_id;
        let trust = TrustedWorktrees::try_get_global(cx).context(restricted())?;
        let store = self.worktree_store();
        ensure!(
            trust.update(cx, |trust, cx| trust.can_trust(&store, tree, cx))
                && !TrustedWorktrees::has_restricted_worktrees(&store, cx),
            "{}",
            restricted()
        );
        let worktree = self
            .worktree_for_id(tree, cx)
            .context(stale())?
            .read(cx)
            .snapshot();
        let opened = self
            .opened_buffers(cx)
            .into_iter()
            .filter_map(|handle| {
                let document = handle.read(cx);
                let path = ProjectPath::from_file(document.file()?.as_ref(), cx);
                (path.worktree_id == tree).then(|| (path, (handle.entity_id(), document.version())))
            })
            .collect::<BTreeMap<_, _>>();
        let document = buffer.read(cx);
        ensure!(anchor.is_valid(document.as_text_snapshot()), "{}", stale());
        let position = anchor.to_point_utf16(document);
        let language = document.language().context(restricted())?.name();
        let java = (file.path.path.extension() == Some("java"))
            .then(|| self.java_semantic_state(tree, None));
        ensure!(
            java.is_none_or(|state| matches!(
                state,
                JavaSemanticState::Ready(_) | JavaSemanticState::Untracked
            )),
            "{}",
            i18n::t("Wait for Java project synchronization")
        );

        let providers = cx
            .try_global::<Providers>()
            .into_iter()
            .flat_map(|registry| &registry.0)
            .filter_map(Weak::upgrade)
            .filter(|entry| {
                self.is_local() && entry.project == cx.weak_entity() && entry.language == language
            })
            .take(MAX_PROVIDERS + 1)
            .collect::<Vec<_>>();
        let snapshot = Arc::new(SymbolSnapshot {
            path: file.path.clone(),
            version: file.version.clone(),
            language: language.clone(),
            position: point_to_lsp(position),
            text: document.as_text_snapshot().as_rope().clone(),
        });
        let lsp = self.lsp_store();
        let mut servers = Vec::new();
        let mut guards = Vec::new();
        let mut work = FuturesUnordered::new();
        let remote = if self.is_via_remote_server() {
            let (remote, request) = peer::request(self, &file, snapshot.position, cx)?;
            work.push(request);
            Some(remote)
        } else {
            let uri = lsp::Uri::from_file_path(worktree.absolutize(&file.path.path))
                .ok()
                .context(stale())?;
            lsp.update(cx, |store, cx| -> Result<()> {
                for id in store.relevant_server_ids_for_capability_check(&buffer, cx) {
                    let server = store.language_server_for_id(id).context(stale())?;
                    let version = store
                        .current_document_version(buffer.read(cx), id)
                        .context(stale())?;
                    let encoding = server.capabilities().position_encoding;
                    ensure!(
                        server.is_connected()
                            && encoding.is_none_or(|encoding| encoding == lsp::PositionEncodingKind::UTF16),
                        "{}",
                        stale()
                    );
                    guards.push(store.prevent_workspace_edits(id).context(stale())?);
                    servers.push(Server {
                        id,
                        instance: Arc::downgrade(&server),
                        version,
                    });
                    enqueue(store, &buffer, &server, &uri, snapshot.position, &work, cx);
                }
                Ok(())
            })?;
            None
        };
        ensure!(
            !work.is_empty() || !providers.is_empty(),
            TraceGap::Unavailable
        );
        let (active, revoked) = async_channel::bounded(1);
        let ids = servers
            .iter()
            .map(|server| server.id)
            .chain(remote.as_ref().map(|remote| remote.server))
            .collect();
        let mut subscriptions = self.observe_trace_document(&file, &trust, ids, &active, cx);
        if let Some(client) = self.remote_client() {
            // The same entity can reconnect without a project-level disconnect.
            // Observe the transition and latch the successful reconnect event.
            subscriptions.push(cx.observe(&client, {
                let active = active.clone();
                move |_, client, cx| {
                    if client.read(cx).connection_state() != remote::ConnectionState::Connected {
                        active.close();
                    }
                }
            }));
            subscriptions.push(cx.subscribe(&client, {
                let active = active.clone();
                move |_, _, _: &remote::RemoteClientEvent, _| {
                    active.close();
                }
            }));
        }
        let mut gaps = BTreeSet::new();
        if providers.len() > MAX_PROVIDERS {
            gaps.insert(TraceGap::Limit);
        }
        let mut cancellations = vec![revoked.clone()];
        let mut callbacks = Vec::new();
        for provider in providers.into_iter().take(MAX_PROVIDERS) {
            cancellations.push(provider.cancelled.clone());
            callbacks.push((provider.callback.clone(), provider.cancelled.clone()));
        }
        let source = Source {
            owner: cx.weak_entity(),
            file,
            language,
            servers,
            remote,
            java,
            active,
            cancellations,
            _subscriptions: subscriptions,
        };

        Ok(cx.spawn(async move |project, cx| {
            ensure!(
                project.read_with(cx, |owner, cx| source.current(owner, cx))?,
                "{}",
                stale()
            );
            for (callback, cancelled) in callbacks {
                let snapshot = snapshot.clone();
                let revoked = revoked.clone();
                let task = cx.background_spawn(async move {
                    if revoked.is_closed() || cancelled.is_closed() {
                        return Reply::Provider(Err(TraceGap::Unavailable));
                    }
                    Reply::Provider(
                        callback
                            .origins(&snapshot)
                            .map_err(|_| TraceGap::Unavailable),
                    )
                });
                work.push(task.boxed_local());
            }
            let mut trace = SymbolTrace {
                source,
                documents: BTreeMap::new(),
                results: Vec::new(),
                gaps,
            };
            let timer = cx.background_executor().timer(LIMIT);
            let cancellation = trace.cancelled();
            let mut collection = Collection {
                tree: worktree,
                opened,
                visited: BTreeSet::new(),
                origins: BTreeMap::new(),
            };
            let timed_out = smol::future::or(
                async {
                    cancellation.await;
                    Err(anyhow::anyhow!(stale()))
                },
                smol::future::or(
                    async {
                        timer.await;
                        Ok(true)
                    },
                    async {
                        while let Some(reply) = work.next().await {
                            collection.collect(reply, &mut trace, cx).await?;
                        }
                        Ok(false)
                    },
                ),
            )
            .await?;
            if timed_out {
                trace.gaps.insert(TraceGap::Timeout);
            }
            drop(work);
            drop(guards);
            let owner = project.upgrade().context(stale())?;
            ensure!(cx.update(|cx| trace.current(&owner, cx)), "{}", stale());
            trace.results = collection.origins.into_values().collect();
            Ok(trace)
        }))
    }
}

struct Collection {
    tree: worktree::Snapshot,
    opened: BTreeMap<ProjectPath, (EntityId, clock::Global)>,
    visited: BTreeSet<ProjectPath>,
    origins: BTreeMap<(ProjectPath, usize, usize), SymbolOrigin>,
}

impl Collection {
    async fn collect(
        &mut self,
        reply: Reply,
        trace: &mut SymbolTrace,
        cx: &mut AsyncApp,
    ) -> Result<()> {
        let mut groups = BTreeMap::<(OriginKind, ProjectPath), Vec<wire::Target>>::new();
        match reply {
            Reply::Language(kind, Ok(payload)) => {
                let rows = match payload {
                    Value::Null => return Ok(()),
                    Value::Array(rows) => rows,
                    row => vec![row],
                };
                if rows.len() > MAX_RESULTS {
                    trace.gaps.insert(TraceGap::Limit);
                }
                for value in rows.into_iter().take(MAX_RESULTS) {
                    if let Some((path, target)) = wire::Target::parse(&value, &self.tree) {
                        groups.entry((kind, path)).or_default().push(target);
                    } else {
                        trace.gaps.insert(TraceGap::Filtered);
                    }
                }
            }
            Reply::Remote(Ok(batch)) => {
                trace.gaps.extend(batch.gaps);
                for (kind, path, target) in batch.rows {
                    groups.entry((kind, path)).or_default().push(target);
                }
            }
            Reply::Provider(Ok(items)) => {
                if items.len() > MAX_RESULTS {
                    trace.gaps.insert(TraceGap::Limit);
                }
                for item in items.into_iter().take(MAX_RESULTS) {
                    if self
                        .opened
                        .get(&item.path)
                        .is_some_and(|(_, version)| *version == item.version)
                    {
                        groups
                            .entry((OriginKind::Contribution, item.path))
                            .or_default()
                            .push(wire::Target {
                                selection: item.range,
                                extent: item.range,
                            });
                    } else {
                        trace.gaps.insert(TraceGap::Filtered);
                    }
                }
            }
            Reply::Remote(Err(gap)) | Reply::Provider(Err(gap)) | Reply::Language(_, Err(gap)) => {
                trace.gaps.insert(gap);
                return Ok(());
            }
        };
        for ((kind, path), rows) in groups {
            if self.visited.len() >= MAX_FILES && !self.visited.contains(&path) {
                trace.gaps.insert(TraceGap::Limit);
                continue;
            }
            self.visited.insert(path.clone());
            let count = rows.len();
            let Some((target, ranges)) = self.resolve(trace, &self.tree, &path, rows, cx).await
            else {
                trace.gaps.insert(TraceGap::Filtered);
                continue;
            };
            if ranges.len() != count {
                trace.gaps.insert(TraceGap::Filtered);
            }
            target.buffer.read_with(cx, |buffer, _| {
                for (start, end) in ranges {
                    if self.origins.len() >= MAX_RESULTS {
                        trace.gaps.insert(TraceGap::Limit);
                        break;
                    }
                    self.origins
                        .entry((path.clone(), start, end))
                        .or_insert_with(|| SymbolOrigin {
                            location: Location {
                                buffer: target.buffer.clone(),
                                range: buffer.anchor_after(start)..buffer.anchor_before(end),
                            },
                            kinds: BTreeSet::new(),
                        })
                        .kinds
                        .insert(kind);
                }
            });
            trace.documents.entry(path).or_insert(target);
        }
        Ok(())
    }

    async fn resolve(
        &self,
        trace: &SymbolTrace,
        tree: &worktree::Snapshot,
        path: &ProjectPath,
        rows: Vec<wire::Target>,
        cx: &mut AsyncApp,
    ) -> Option<(Document, Vec<(usize, usize)>)> {
        let owner = &trace.source.owner;
        let allowed = |project: &Project, cx: &App| {
            trace.source.current(project, cx)
                && can_inspect_source(project, path, false, cx)
                && tree.entry_for_path(&path.path) == project.entry_for_path(path, cx)
        };
        let (buffer, fs) = owner
            .read_with(cx, |project, cx| {
                if !allowed(project, cx) {
                    return None;
                }
                let buffer = project.get_open_buffer(path, cx);
                match (self.opened.get(path), &buffer) {
                    (Some((id, version)), Some(handle))
                        if handle.entity_id() == *id && handle.read(cx).version() == *version => {}
                    (None, Some(handle))
                        if trace.documents.get(path).is_some_and(|document| {
                            &document.buffer == handle && document.current(project, cx)
                        }) => {}
                    (None, None) if project.is_local() => {}
                    _ => return None,
                }
                Some((buffer, project.fs().clone()))
            })
            .ok()??;
        let text = if let Some(buffer) = &buffer {
            buffer.read_with(cx, |buffer, _| buffer.as_text_snapshot().as_rope().clone())
        } else {
            let absolute = tree.absolutize(&path.path);
            let active = trace.source.active.clone();
            cx.background_spawn(async move {
                if active.is_closed() {
                    return None;
                }
                crate::java_project::source::read_document(&absolute, &fs)
                    .await
                    .ok()
            })
            .await?
        };
        let ranges = rows
            .into_iter()
            .filter_map(|row| row.offsets(&text))
            .collect::<Vec<_>>();
        if ranges.is_empty() {
            return None;
        }
        let handle = match buffer {
            Some(handle) => handle,
            None => {
                let task = owner
                    .update(cx, |project, cx| {
                        (allowed(project, cx) && project.get_open_buffer(path, cx).is_none())
                            .then(|| project.open_buffer(path.clone(), cx))
                    })
                    .ok()??;
                let handle = task.await.ok()?;
                handle.read_with(cx, |buffer, _| {
                    (!buffer.is_dirty()
                        && text.chars().eq(buffer.as_text_snapshot().as_rope().chars()))
                    .then_some(())
                })?;
                handle
            }
        };
        let target = owner
            .read_with(cx, |project, cx| {
                allowed(project, cx)
                    .then(|| Document::capture(project, &handle, cx))
                    .flatten()
            })
            .ok()??;
        (target.path == *path).then_some((target, ranges))
    }
}
