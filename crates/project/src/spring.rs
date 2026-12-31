pub mod beans;
mod classpath;
pub mod configuration;
pub mod dashboard;
mod documents;
pub mod endpoints;
#[cfg(any(test, feature = "test-support"))]
pub mod fixture;
pub mod graph;
#[cfg(test)]
mod integration;
mod main_class;
pub mod microservices;
pub mod related;
mod service;

pub(crate) use classpath::validate_boot_paths;
pub use classpath::{SpringClasspathIssue, SpringModule};
pub use main_class::SpringMainClass;

use crate::{
    Project, WorktreeId,
    java_project::{JavaImportStatus, JavaProjectSnapshot},
    java_runtime,
    trusted_worktrees::TrustedWorktrees,
};
use anyhow::{Context as _, Result, ensure};
use beans::BeanIndex;
use gpui::{App, AppContext as _, Context, Task};
use lsp::LanguageServerId;
use serde_json::Value;
use service::{Connection, Launch};
use settings::{Settings as _, SettingsLocation};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use util::ResultExt as _;
use worktree::{PathChange, UpdatedEntriesSet, WorktreeSettings};

type Modules = BTreeMap<String, SpringModule>;
type Replies = BTreeMap<String, Value>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SpringStatus {
    Importing,
    NoSpring,
    NotConfigured,
    Starting,
    Indexing,
    Ready,
    Incomplete,
    Failed(String),
}

pub struct SpringProject {
    pub tree: WorktreeId,
    pub jdt: LanguageServerId,
    pub revision: u64,
    pub status: SpringStatus,
    pub modules: Arc<Modules>,
    pub issues: BTreeMap<PathBuf, BTreeSet<SpringClasspathIssue>>,
    pub index: Option<Arc<BeanIndex>>,
    graph: Option<Arc<graph::BeanGraph>>,
    endpoints: Option<Arc<endpoints::EndpointIndex>>,
    configuration: configuration::State,
    cloud: microservices::State,
    endpoint_lifetime: Arc<()>,
    pub main_classes: Vec<SpringMainClass>,
    pub pending_modules: BTreeSet<String>,
    snapshot: Arc<JavaProjectSnapshot>,
    launch: Launch,
    other_roots: Vec<PathBuf>,
    epoch: u64,
    update: Option<Task<()>>,
    refresh: Option<Task<()>>,
    watchdog: Option<Task<()>>,
    connection: Option<Arc<Connection>>,
    replies: Arc<Replies>,
    source_settings: WorktreeSettings,
    index_generation: u64,
    awaiting_sources: BTreeSet<String>,
    indexed_files: Option<worktree::Snapshot>,
    rescan: bool,
    pending_paths: ChangedSources,
    documents: documents::Documents,
}

pub fn is_configuration_file(path: &Path) -> bool {
    matches!(
        documents::language_id(path),
        Some("spring-boot-properties" | "spring-boot-properties-yaml")
    )
}

struct Scan {
    pub paths: Vec<Arc<util::rel_path::RelPath>>,
    pub done: futures::channel::oneshot::Sender<worktree::Snapshot>,
}

fn json_body<'a>(
    headers: &[httparse::Header<'_>],
    mut body: &'a [u8],
    decoded: &'a mut Vec<u8>,
    allowed: &[&str],
) -> Option<&'a [u8]> {
    let mut content_type = None;
    let mut length = None;
    let mut chunked = false;
    for header in headers {
        if header.name.eq_ignore_ascii_case("Content-Type") {
            let mime = std::str::from_utf8(header.value)
                .ok()?
                .split(';')
                .next()?
                .trim();
            if content_type.replace(mime).is_some() {
                return None;
            }
        } else if header.name.eq_ignore_ascii_case("Content-Length") {
            let value = std::str::from_utf8(header.value)
                .ok()?
                .parse::<usize>()
                .ok()?;
            if length.replace(value).is_some() {
                return None;
            }
        } else if header.name.eq_ignore_ascii_case("Transfer-Encoding") {
            if chunked || !header.value.eq_ignore_ascii_case(b"chunked") {
                return None;
            }
            chunked = true;
        } else if header.name.eq_ignore_ascii_case("Content-Encoding") {
            return None;
        }
    }
    let mime = content_type?;
    if !allowed
        .iter()
        .any(|allowed| mime.eq_ignore_ascii_case(allowed))
    {
        return None;
    }
    if length.is_some_and(|length| chunked || length != body.len()) {
        return None;
    }
    if chunked {
        loop {
            let httparse::Status::Complete((offset, length)) =
                httparse::parse_chunk_size(body).ok()?
            else {
                return None;
            };
            let (chunk, remaining) = body
                .get(offset..)?
                .split_at_checked(length.try_into().ok()?)?;
            body = remaining.strip_prefix(b"\r\n")?;
            if chunk.is_empty() {
                if !body.is_empty() {
                    return None;
                }
                break;
            }
            decoded.extend_from_slice(chunk);
        }
        body = decoded;
    }

    Some(body)
}

fn verified_handle(file: &std::fs::File, expected: &Path, fs: &Arc<dyn fs::Fs>) -> Result<bool> {
    let actual = fs::FileHandle::current_path(file, fs)?;
    let meta = file.metadata()?;
    Ok(meta.is_file()
        && meta.len() <= 2 * 1024 * 1024
        && util::paths::SanitizedPath::new(&actual).as_path() == expected)
}

fn scan_channel(
    worktree: gpui::Entity<worktree::Worktree>,
    lifetime: std::sync::Weak<()>,
    cx: &mut Context<Project>,
) -> (async_channel::Sender<Scan>, Task<()>) {
    let (scan, requests) = async_channel::bounded::<Scan>(1);
    let scan_task = cx.spawn(async move |_, cx| {
        use futures::StreamExt as _;
        while let Ok(request) = requests.recv().await {
            if lifetime.strong_count() == 0 {
                break;
            }
            let Some(mut scan) = worktree.read_with(cx, |tree, _| {
                tree.as_local()
                    .map(|tree| tree.refresh_entries_for_paths(request.paths))
            }) else {
                break;
            };
            scan.next().await;
            if lifetime.strong_count() == 0
                || request
                    .done
                    .send(worktree.read_with(cx, |tree, _| tree.snapshot()))
                    .is_err()
            {
                break;
            }
        }
    });
    (scan, scan_task)
}

type ChangedSources = BTreeMap<Arc<util::rel_path::RelPath>, bool>;

async fn source_events(
    fs: &dyn fs::Fs,
    root: &Path,
    files: &worktree::Snapshot,
    previous: Option<&worktree::Snapshot>,
    settings: &WorktreeSettings,
    pending: ChangedSources,
) -> Result<(Vec<lsp::FileEvent>, Vec<lsp::FileEvent>)> {
    let mut events = Vec::new();
    let mut replacements = Vec::new();
    for (relative, explicit) in pending {
        let path = root.join(relative.as_std_path());
        if !graph::visible_source(files, settings, root, &path) {
            continue;
        }
        let uri = lsp::Uri::from_file_path(&path)
            .map_err(|_| anyhow::anyhow!("Invalid Spring source path"))?;
        let old = previous.and_then(|files| files.entry_for_path(&relative));
        let typ = match fs.metadata(&path).await? {
            Some(meta) if meta.is_symlink || meta.is_dir || meta.is_fifo => {
                continue;
            }
            Some(meta)
                if !explicit
                    && old.is_some_and(|old| {
                        old.mtime == Some(meta.mtime)
                            && old.inode == meta.inode
                            && old.size == meta.len
                    }) =>
            {
                continue;
            }
            Some(meta) => {
                let resolved = fs.canonicalize(&path).await?;
                if resolved != path {
                    continue;
                }
                // Spring Tools compares Java File.lastModified in milliseconds.
                // A replacement can preserve both the length and the timestamp.
                // Retire the old indexed file before publishing its new identity.
                let millis = |stamp: fs::MTime| {
                    stamp
                        .to_seconds_and_nanos_for_persistence()
                        .map(|(seconds, nanos)| (seconds, nanos / 1_000_000))
                };
                let previous = old.and_then(|old| old.mtime).and_then(millis);
                if explicit && (previous.is_none() || previous == millis(meta.mtime)) {
                    replacements.push(lsp::FileEvent {
                        uri: uri.clone(),
                        typ: lsp::FileChangeType::DELETED,
                    });
                    lsp::FileChangeType::CREATED
                } else if old.is_none() {
                    lsp::FileChangeType::CREATED
                } else {
                    lsp::FileChangeType::CHANGED
                }
            }
            None if explicit || old.is_some() => lsp::FileChangeType::DELETED,
            None => continue,
        };
        events.push(lsp::FileEvent { uri, typ });
    }
    Ok((replacements, events))
}

fn owned_path(root: &Path, others: &[PathBuf], path: &Path) -> bool {
    path.starts_with(root)
        && !path
            .components()
            .any(|part| matches!(part, std::path::Component::ParentDir))
        && !others
            .iter()
            .any(|other| path.starts_with(other) && (other == root || !root.starts_with(other)))
}

fn source_settings(tree: WorktreeId, cx: &App) -> &WorktreeSettings {
    WorktreeSettings::get(
        Some(SettingsLocation {
            worktree_id: tree,
            path: util::rel_path::RelPath::empty(),
        }),
        cx,
    )
}

impl SpringProject {
    pub(crate) fn context_generation(&self) -> (u64, u64, bool) {
        (
            self.index_generation,
            self.configuration_generation(),
            self.index.is_some(),
        )
    }

    fn invalidate_index(&mut self) {
        self.index = None;
        self.graph = None;
        self.endpoints = None;
        self.configuration.invalidate();
        self.cloud = Default::default();
        self.endpoint_lifetime = Arc::new(());
        self.main_classes.clear();
    }

    pub fn module(&self, path: &Path) -> Option<&SpringModule> {
        if !owned_path(&self.snapshot.root, &self.other_roots, path) {
            return None;
        }
        let [owner] = self.snapshot.owners(path) else {
            return None;
        };
        self.modules
            .values()
            .find(|module| module.directory == owner.module)
    }

    fn supports_document(&self, path: &Path) -> bool {
        self.module(path)
            .is_some_and(|module| module.has_source(path))
    }

    pub fn server_id(&self) -> Option<LanguageServerId> {
        self.connection
            .as_ref()
            .map(|connection| connection.server.server_id())
    }

    pub fn uses_launcher(&self, jar: Option<&Path>, jdks: &settings::JdkSettingsContent) -> bool {
        self.launch.matches_settings(&self.snapshot.root, jar, jdks)
    }

    pub fn has_unsaved_changes(&self, cx: &App) -> bool {
        self.documents.dirty(cx)
    }

    fn serving(&self) -> bool {
        self.connection
            .as_ref()
            .is_some_and(|connection| connection.alive())
            && !matches!(
                self.status,
                SpringStatus::Importing | SpringStatus::Starting | SpringStatus::Failed(_)
            )
    }
}

#[derive(Default)]
pub(crate) struct SpringProjects {
    pub(crate) slots: BTreeMap<LanguageServerId, SpringProject>,
    epoch: u64,
}

impl Project {
    pub fn spring_project(&self, tree: WorktreeId) -> Option<&SpringProject> {
        if !self.is_local() || self.is_shared() {
            return None;
        }
        let mut slots = self.spring.slots.values().filter(|slot| slot.tree == tree);
        let slot = slots.next()?;
        slots.next().is_none().then_some(slot)
    }

    pub fn restart_spring_tools(&mut self, tree: WorktreeId, cx: &mut Context<Self>) {
        self.stop_spring_tree(tree, cx);
        self.sync_spring_projects(cx);
    }

    pub(crate) fn observe_spring_settings(cx: &mut Context<Self>) {
        cx.observe_global::<settings::SettingsStore>(|project, cx| {
            if project.spring.slots.is_empty() {
                return;
            }
            let refresh = project
                .spring
                .slots
                .values_mut()
                .filter_map(|slot| {
                    let settings = source_settings(slot.tree, cx);
                    if settings.private_files == slot.source_settings.private_files
                        && settings.file_scan_exclusions
                            == slot.source_settings.file_scan_exclusions
                        && settings.scan_symlinks == slot.source_settings.scan_symlinks
                    {
                        return None;
                    }
                    slot.source_settings = settings.clone();
                    slot.rescan = true;
                    Some((slot.jdt, slot.server_id()?))
                })
                .collect::<Vec<_>>();
            if !refresh.is_empty() {
                project.prune_spring_documents(cx);
                for (jdt, server) in refresh {
                    project.spring_index_changed(jdt, server, BTreeSet::new(), cx);
                }
            }
            let launch = Launch::read(cx);
            if project
                .spring
                .slots
                .values()
                .any(|slot| !slot.launch.matches(&launch, &slot.snapshot.root))
            {
                project.sync_spring_projects(cx);
            }
        })
        .detach();
    }

    fn require_spring_access(&self, jdt: LanguageServerId, cx: &mut App) -> Result<()> {
        let slot = self
            .spring
            .slots
            .get(&jdt)
            .context("Spring project closed")?;
        ensure!(
            self.is_local() && !self.is_shared(),
            "Spring Tools requires a local, unshared project"
        );
        let worktree = self
            .worktree_for_id(slot.tree, cx)
            .context("Spring worktree closed")?;
        let tree = worktree.read(cx);
        ensure!(
            tree.is_local()
                && tree.is_visible()
                && !tree.is_single_file()
                && tree.abs_path() == slot.snapshot.root,
            "Invalid Spring project root"
        );
        ensure!(
            self.java_projects_for_worktree(slot.tree).count() == 1,
            "Ambiguous Spring Java project"
        );
        let state = self
            .java_projects_for_worktree(slot.tree)
            .find(|(id, _)| *id == jdt)
            .context("Java project closed")?
            .1;
        ensure!(
            state.status() == &JavaImportStatus::Ready
                && state
                    .snapshot()
                    .is_some_and(|snapshot| snapshot.revision == slot.revision)
                && self
                    .lsp_store
                    .read(cx)
                    .language_server_for_id(jdt)
                    .is_some_and(|server| server.name() == java_runtime::JDTLS),
            "Java project changed"
        );
        let trust = TrustedWorktrees::try_get_global(cx).context("Missing worktree trust")?;
        ensure!(
            trust.update(cx, |trust, cx| trust.can_trust(
                &self.worktree_store,
                slot.tree,
                cx
            )),
            "Restricted worktree"
        );
        Ok(())
    }

    pub(crate) fn stop_spring_tree(&mut self, tree: WorktreeId, cx: &mut Context<Self>) {
        let ids: Vec<_> = self
            .spring
            .slots
            .values()
            .filter(|slot| slot.tree == tree)
            .map(|slot| slot.jdt)
            .collect();
        for id in ids {
            self.stop_spring(id, cx);
        }
    }

    pub(crate) fn stop_spring(&mut self, id: LanguageServerId, cx: &mut Context<Self>) {
        if let Some(slot) = self.spring.slots.remove(&id) {
            if let Some(connection) = slot.connection {
                self.detach_spring(&connection, cx);
            }
            cx.notify();
        }
    }

    pub(crate) fn stop_all_spring(&mut self, cx: &mut Context<Self>) {
        for id in self.spring.slots.keys().copied().collect::<Vec<_>>() {
            self.stop_spring(id, cx);
        }
    }

    fn detach_spring(&self, connection: &Connection, cx: &mut Context<Self>) {
        connection.stop();
        let id = connection.server.server_id();
        self.lsp_store.update(cx, |store, cx| {
            store.clear_local_diagnostic_source(id, cx);
            store.unregister_supplementary_language_server(id, cx);
        });
    }

    pub(crate) fn sync_spring_projects(&mut self, cx: &mut Context<Self>) {
        if !self.is_local() || self.is_shared() {
            self.stop_all_spring(cx);
            return;
        }
        let launch = Launch::read(cx);
        let imports = self.spring_imports();
        let all_roots = java_runtime::local_roots(&self.worktree_store, cx);
        for (tree, id, status, snapshot) in imports {
            let Some(worktree) = self.worktree_for_id(tree, cx) else {
                self.stop_spring(id, cx);
                continue;
            };
            let root = worktree.read(cx).abs_path();
            let others: Vec<_> = all_roots
                .iter()
                .filter(|path| path.as_path() != root.as_ref())
                .cloned()
                .collect();
            if self.spring.slots.get(&id).is_some_and(|slot| {
                !slot.launch.matches(&launch, &root)
                    || slot.other_roots != others
                    || (status != JavaImportStatus::Ready && slot.update.is_some())
            }) {
                self.stop_spring(id, cx);
            }
            if !worktree.read(cx).is_visible() || self.java_projects_for_worktree(tree).count() != 1
            {
                self.stop_spring(id, cx);
                continue;
            }
            if status == JavaImportStatus::Restricted
                || matches!(status, JavaImportStatus::Failed(_))
            {
                self.stop_spring(id, cx);
                continue;
            }
            if status != JavaImportStatus::Ready {
                if let Some(slot) = self.spring.slots.get_mut(&id) {
                    slot.status = SpringStatus::Importing;
                    slot.invalidate_index();
                    slot.refresh = None;
                    slot.update = None;
                }
                continue;
            }
            let Some(snapshot) = snapshot else { continue };
            if self.spring.slots.get(&id).is_some_and(|slot| {
                slot.revision == snapshot.revision && slot.status != SpringStatus::Importing
            }) {
                continue;
            }
            if self.lsp_store.read(cx).language_server_for_id(id).is_none() {
                continue;
            }
            if self
                .spring
                .slots
                .get(&id)
                .is_some_and(|slot| slot.update.is_some())
            {
                self.stop_spring(id, cx);
            }
            self.spring.epoch += 1;
            let epoch = self.spring.epoch;
            let slot = self
                .spring
                .slots
                .entry(id)
                .or_insert_with(|| SpringProject {
                    tree,
                    jdt: id,
                    revision: snapshot.revision,
                    status: SpringStatus::Importing,
                    modules: Arc::default(),
                    issues: Default::default(),
                    index: None,
                    graph: None,
                    endpoints: None,
                    configuration: Default::default(),
                    cloud: Default::default(),
                    endpoint_lifetime: Arc::new(()),
                    main_classes: vec![],
                    pending_modules: Default::default(),
                    snapshot: snapshot.clone(),
                    launch: launch.clone(),
                    other_roots: others.clone(),
                    epoch,
                    update: None,
                    refresh: None,
                    watchdog: None,
                    connection: None,
                    replies: Arc::default(),
                    source_settings: source_settings(tree, cx).clone(),
                    index_generation: 0,
                    awaiting_sources: BTreeSet::new(),
                    indexed_files: None,
                    rescan: false,
                    pending_paths: BTreeMap::new(),
                    documents: Default::default(),
                });
            slot.epoch = epoch;
            slot.snapshot = snapshot.clone();
            slot.revision = snapshot.revision;
            slot.refresh = None;
            slot.invalidate_index();
            slot.status = SpringStatus::Importing;
            let launch = launch.clone();

            let task = cx.spawn(async move |project, cx| {
                if let Err(error) = project
                    .update(cx, |project, cx| project.require_spring_access(id, cx))
                    .and_then(|result| result)
                {
                    if let Some(project) = project.upgrade() {
                        project.update(cx, |project, cx| {
                            project.spring_failed(id, epoch, error.to_string(), cx)
                        });
                    }
                    return;
                }
                let root = snapshot.root.clone();
                let (modules, issues) = cx
                    .background_spawn(async move { classpath::scan(&snapshot, &others).await })
                    .await;
                let input = project.update(cx, |project, cx| {
                    project.require_spring_access(id, cx)?;
                    let slot = project
                        .spring
                        .slots
                        .get_mut(&id)
                        .context("Spring project closed")?;
                    ensure!(slot.epoch == epoch, "Spring project changed");
                    let previous = std::mem::replace(&mut slot.modules, Arc::new(modules));
                    slot.issues = issues;
                    if slot.modules.is_empty() || launch.jar.is_none() {
                        slot.status = if slot.modules.is_empty() {
                            SpringStatus::NoSpring
                        } else {
                            SpringStatus::NotConfigured
                        };
                        let old = slot.connection.take();
                        slot.update = None;
                        slot.replies = Arc::default();
                        slot.watchdog = None;
                        slot.documents = Default::default();
                        if let Some(old) = old {
                            project.detach_spring(&old, cx);
                        }
                        cx.notify();
                        return Ok::<_, anyhow::Error>(None);
                    }
                    slot.status = SpringStatus::Starting;
                    cx.notify();
                    Ok(Some((
                        previous,
                        slot.modules.clone(),
                        slot.connection.clone(),
                        project.languages().next_language_server_id(),
                        java_runtime::local_roots(&project.worktree_store, cx),
                    )))
                });
                let result = async {
                    let Some((previous, modules, existing, server_id, roots)) = input?? else {
                        return Ok::<_, anyhow::Error>(None);
                    };
                    let (connection, previous) = match existing {
                        Some(connection) if connection.alive() => (connection, previous),
                        _ => (
                            Connection::start(
                                project.clone(),
                                id,
                                server_id,
                                root,
                                launch,
                                roots,
                                cx,
                            )
                            .await?,
                            Arc::default(),
                        ),
                    };
                    let changes = cx
                        .background_spawn(async move { classpath::changes(&previous, &modules) })
                        .await;
                    project.update(cx, |project, cx| project.require_spring_access(id, cx))??;
                    connection.update(changes).await?;
                    Ok(Some(connection))
                }
                .await;
                if let Ok(Some(connection)) = &result {
                    if let Some(project) = project.upgrade() {
                        project.update(cx, |project, cx| {
                            project.spring_connected(id, epoch, connection.clone(), cx)
                        });
                    }
                } else if let Err(error) = result
                    && let Some(project) = project.upgrade()
                {
                    project.update(cx, |project, cx| {
                        project.spring_failed(id, epoch, error.to_string(), cx)
                    });
                }
            });
            if let Some(slot) = self.spring.slots.get_mut(&id) {
                slot.update = Some(task);
            }
        }
        cx.notify();
    }

    fn spring_failed(
        &mut self,
        jdt: LanguageServerId,
        epoch: u64,
        error: String,
        cx: &mut Context<Self>,
    ) {
        if let Some(slot) = self.spring.slots.get_mut(&jdt)
            && slot.epoch == epoch
        {
            slot.status = SpringStatus::Failed(error);
            slot.invalidate_index();
            slot.update = None;
            slot.refresh = None;
            slot.watchdog = None;
            slot.documents = Default::default();
            if let Some(connection) = slot.connection.take() {
                self.detach_spring(&connection, cx);
            }
            cx.notify();
        }
    }

    fn spring_connected(
        &mut self,
        jdt: LanguageServerId,
        epoch: u64,
        connection: Arc<Connection>,
        cx: &mut Context<Self>,
    ) {
        if self.require_spring_access(jdt, cx).is_err() {
            return;
        }
        let Some(slot) = self
            .spring
            .slots
            .get_mut(&jdt)
            .filter(|slot| slot.epoch == epoch)
        else {
            return;
        };
        let server = connection.server.server_id();
        let previous = slot.connection.replace(connection.clone());
        if previous
            .as_ref()
            .is_none_or(|old| old.server.server_id() != server)
        {
            slot.documents = Default::default();
            self.lsp_store.update(cx, |store, cx| {
                if let Some(old) = previous {
                    old.stop();
                    let id = old.server.server_id();
                    store.clear_local_diagnostic_source(id, cx);
                    store.unregister_supplementary_language_server(id, cx);
                }
                store.register_supplementary_language_server(
                    server,
                    service::NAME,
                    connection.server.clone(),
                    cx,
                );
            });
        }
        slot.status = SpringStatus::Indexing;
        slot.update = None;
        slot.replies = Arc::default();
        slot.pending_modules.clear();
        slot.awaiting_sources.clear();
        slot.indexed_files = None;
        slot.pending_paths.clear();
        slot.rescan = false;
        let weak = Arc::downgrade(&connection);
        slot.watchdog = Some(cx.spawn(async move |project, cx| {
            loop {
                cx.background_executor().timer(Duration::from_secs(5)).await;
                let Some(connection) = weak.upgrade() else {
                    return;
                };
                if !connection.alive() {
                    project
                        .update(cx, |project, cx| {
                            project.spring_failed(
                                jdt,
                                epoch,
                                "Spring Tools disconnected".into(),
                                cx,
                            )
                        })
                        .log_err();
                    return;
                }
            }
        }));
        self.sync_spring_buffers(jdt, cx);
        self.spring_index_changed(jdt, server, BTreeSet::new(), cx);
        cx.notify();
    }

    pub(crate) fn spring_files_changed(
        &mut self,
        tree: WorktreeId,
        changes: &UpdatedEntriesSet,
        cx: &mut Context<Self>,
    ) {
        self.prune_spring_documents(cx);
        let Some(slot) = self.spring_project(tree).filter(|slot| slot.serving()) else {
            return;
        };
        let Some(server) = slot.server_id() else {
            return;
        };
        let jdt = slot.jdt;
        let config_changed = changes.iter().any(|(path, _, change)| {
            if *change == PathChange::Loaded {
                return false;
            }
            let relative = path.as_std_path();
            let file = slot.snapshot.root.join(&relative);
            (is_configuration_file(&relative)
                || relative.file_name().is_some_and(|name| {
                    name == "spring-configuration-metadata.json"
                        || name == "additional-spring-configuration-metadata.json"
                })
                || path.extension() == Some("properties"))
                && slot.supports_document(&file)
        });
        let mut names = BTreeSet::new();
        let mut recheck = Vec::new();
        for (path, _, change) in changes.iter() {
            if *change == PathChange::Loaded || path.extension() != Some("java") {
                continue;
            }
            let file = slot.snapshot.root.join(path.as_std_path());
            let Some(module) = slot.module(&file).filter(|module| module.has_source(&file)) else {
                continue;
            };
            names.insert(module.name.clone());
            // A settings rescan synthesizes removals and additions for unchanged
            // paths. An explicit update during that scan must survive coalescing.
            let explicit = match change {
                PathChange::Updated | PathChange::AddedOrUpdated => true,
                PathChange::Removed => !slot.rescan,
                PathChange::Added | PathChange::Loaded => false,
            };
            recheck.push((path.clone(), explicit));
        }
        if config_changed {
            self.configuration_changed(jdt, cx);
        }
        if names.is_empty() || self.require_spring_access(jdt, cx).is_err() {
            return;
        }
        if let Some(slot) = self.spring.slots.get_mut(&jdt) {
            for (path, explicit) in recheck {
                *slot.pending_paths.entry(path).or_default() |= explicit;
            }
        }
        self.spring_index_changed(jdt, server, names, cx);
    }

    fn spring_index_reported(
        &mut self,
        jdt: LanguageServerId,
        server: LanguageServerId,
        names: BTreeSet<String>,
        cx: &mut Context<Self>,
    ) {
        if let Some(slot) = self
            .spring
            .slots
            .get_mut(&jdt)
            .filter(|slot| slot.server_id() == Some(server))
        {
            slot.awaiting_sources.retain(|name| !names.contains(name));
        }
        self.spring_index_changed(jdt, server, names, cx);
    }

    fn spring_index_changed(
        &mut self,
        jdt: LanguageServerId,
        server: LanguageServerId,
        names: BTreeSet<String>,
        cx: &mut Context<Self>,
    ) {
        let Some(slot) = self.spring.slots.get_mut(&jdt) else {
            return;
        };
        if slot.server_id() != Some(server) || !slot.serving() {
            return;
        }
        let targets: Vec<_> = slot
            .modules
            .values()
            .filter(|module| names.is_empty() || names.contains(&module.name))
            .cloned()
            .collect();
        if targets.is_empty() {
            return;
        }
        slot.pending_modules
            .extend(targets.into_iter().map(|module| module.name));
        let targets: Vec<_> = slot
            .modules
            .values()
            .filter(|module| slot.pending_modules.contains(&module.name))
            .cloned()
            .collect();
        let Some(connection) = slot.connection.clone() else {
            return;
        };
        let Some(java) = self.lsp_store.read(cx).language_server_for_id(jdt) else {
            return;
        };
        let snapshot = slot.snapshot.clone();
        let previous = slot.replies.clone();
        let other_roots = slot.other_roots.clone();
        let epoch = slot.epoch;
        let tree = slot.tree;
        // A Java save can move an injection site without changing the classpath
        // revision. Revoke all locations before awaiting the service notification.
        slot.index_generation = slot.index_generation.wrapping_add(1);
        let generation = slot.index_generation;
        let rescan = slot.rescan;
        let recheck = rescan || !slot.pending_paths.is_empty();
        slot.invalidate_index();
        self.lsp_store.update(cx, |store, cx| {
            store.clear_local_diagnostic_source(server, cx)
        });
        slot.status = SpringStatus::Indexing;
        cx.notify();
        slot.refresh = Some(cx.spawn(async move |project, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(150))
                .await;
            let result = async {
                // Private and excluded flags come from the worktree scan. A
                // freshly restored path must not inherit the preceding scan's flags.
                if rescan {
                    let scan = project
                        .read_with(cx, |project, cx| {
                            let worktree = project.worktree_for_id(tree, cx)?;
                            Some(worktree.read(cx).as_local()?.scan_complete())
                        })?
                        .context("Spring worktree closed")?;
                    scan.await;
                }
                let (files, settings) = project.read_with(cx, |project, cx| {
                    let tree = project
                        .worktree_for_id(tree, cx)
                        .context("Spring worktree closed")?;
                    let tree = tree.read(cx);
                    Ok::<_, anyhow::Error>((
                        tree.snapshot(),
                        source_settings(tree.id(), cx).clone(),
                    ))
                })??;
                if recheck {
                    let (pending, previous, fs) = project.read_with(cx, |project, _| {
                        let slot = project
                            .spring
                            .slots
                            .get(&jdt)
                            .context("Spring worktree closed")?;
                        Ok::<_, anyhow::Error>((
                            slot.pending_paths.clone(),
                            slot.indexed_files.clone(),
                            project.fs().clone(),
                        ))
                    })??;
                    let (replacements, events) = cx
                        .background_spawn({
                            let files = files.clone();
                            let root = snapshot.root.clone();
                            let settings = settings.clone();
                            async move {
                                source_events(
                                    fs.as_ref(),
                                    &root,
                                    &files,
                                    previous.as_ref(),
                                    &settings,
                                    pending,
                                )
                                .await
                            }
                        })
                        .await?;
                    project.update(cx, |project, cx| {
                        project.require_spring_access(jdt, cx)?;
                        let slot = project
                            .spring
                            .slots
                            .get_mut(&jdt)
                            .filter(|slot| {
                                slot.index_generation == generation
                                    && slot.server_id() == Some(server)
                            })
                            .context("Spring index changed")?;
                        // The server groups events by kind within each notification.
                        // Send two ordered frames so creation can never precede eviction.
                        if !replacements.is_empty() {
                            connection
                                .server
                                .notify::<lsp::notification::DidChangeWatchedFiles>(
                                    lsp::DidChangeWatchedFilesParams {
                                        changes: replacements,
                                    },
                                )?;
                        }
                        if !events.is_empty() {
                            let affected = events
                                .iter()
                                .filter_map(|event| {
                                    let file = event.uri.to_file_path().ok()?;
                                    Some(slot.module(&file)?.name.clone())
                                })
                                .collect::<BTreeSet<_>>();
                            connection
                                .server
                                .notify::<lsp::notification::DidChangeWatchedFiles>(
                                    lsp::DidChangeWatchedFilesParams { changes: events },
                                )?;
                            slot.awaiting_sources.extend(affected);
                        }
                        slot.pending_paths.clear();
                        slot.rescan = false;
                        anyhow::Ok(())
                    })??;
                }
                // A watched-file notification is asynchronous. The server can
                // still answer beans() using the previous scheduled job. Its
                // index/updated notification starts a newer generation. If that
                // never arrives, omit the unconfirmed module instead of reusing it.
                let unconfirmed = project
                    .read_with(cx, |project, _| {
                        project
                            .spring
                            .slots
                            .get(&jdt)
                            .map(|slot| slot.awaiting_sources.clone())
                    })?
                    .context("Spring worktree closed")?;
                if !unconfirmed.is_empty() {
                    cx.background_executor().timer(Duration::from_secs(8)).await;
                }
                let mut changes = BTreeMap::new();
                let mut missing = BTreeSet::new();
                for module in &targets {
                    if unconfirmed.contains(&module.name) {
                        missing.insert(module.name.clone());
                        changes.insert(module.name.clone(), Value::Null);
                        continue;
                    }
                    project.update(cx, |project, cx| project.require_spring_access(jdt, cx))??;
                    let reply = connection.beans(module).await?;
                    if reply.is_null() {
                        missing.insert(module.name.clone());
                    }
                    changes.insert(module.name.clone(), reply);
                }
                let indexed_files = files.clone();
                let (replies, index) = cx
                    .background_spawn(async move {
                        let mut replies = (*previous).clone();
                        for (name, reply) in changes {
                            if reply.is_null() {
                                replies.remove(&name);
                            } else {
                                replies.insert(name, reply);
                            }
                        }
                        let mut index = BeanIndex::build(&snapshot, replies.clone())?;
                        index.check_sources(&snapshot, &other_roots, |path| {
                            graph::visible_source(&files, &settings, &snapshot.root, path)
                        })?;
                        Ok::<_, anyhow::Error>((Arc::new(replies), Arc::new(index)))
                    })
                    .await?;
                let mains = main_class::discover(java, index.clone()).await;
                Ok::<_, anyhow::Error>((replies, index, mains, missing, indexed_files))
            }
            .await;
            project
                .update(cx, |project, cx| {
                    if project.require_spring_access(jdt, cx).is_err() {
                        return;
                    }
                    let Some(slot) = project.spring.slots.get_mut(&jdt).filter(|slot| {
                        slot.epoch == epoch
                            && slot.index_generation == generation
                            && slot.server_id() == Some(server)
                    }) else {
                        return;
                    };
                    match result {
                        Ok((replies, index, mains, missing, indexed_files)) => {
                            slot.rescan = false;
                            slot.pending_paths.clear();
                            slot.indexed_files = Some(indexed_files);
                            slot.replies = replies;
                            slot.pending_modules = missing;
                            slot.status = if index.omitted > 0
                                || !slot.pending_modules.is_empty()
                                || slot
                                    .modules
                                    .values()
                                    .any(|module| !module.issues.is_empty())
                            {
                                SpringStatus::Incomplete
                            } else {
                                SpringStatus::Ready
                            };
                            slot.index = Some(index);
                            slot.main_classes = mains;
                        }
                        Err(error) => {
                            slot.status = SpringStatus::Failed(error.to_string());
                            slot.invalidate_index();
                        }
                    }
                    if slot.documents.has_configuration(cx) {
                        project.refresh_configuration(tree, cx);
                    }
                    cx.notify();
                })
                .log_err();
        }));
        cx.notify();
    }
}

fn configured_server_jar(settings: &settings::SettingsContent) -> Option<&Path> {
    let config = settings
        .project
        .lsp
        .0
        .get("spring-boot")?
        .settings
        .as_ref()?;
    config
        .get("server_jar")?
        .as_str()
        .filter(|path| !path.is_empty())
        .map(Path::new)
}

/// Executables come exclusively from user settings, never project overrides.
pub fn user_server_jar(cx: &App) -> Option<PathBuf> {
    cx.try_global::<settings::SettingsStore>()?
        .get_content_for_file(settings::SettingsFile::User)
        .and_then(configured_server_jar)
        .map(Path::to_owned)
}

pub async fn validate_server_jar(
    fs: &dyn fs::Fs,
    path: &Path,
    roots: &[PathBuf],
) -> Result<PathBuf> {
    let outside = |path: &Path| {
        path.is_absolute()
            && path.extension().is_some_and(|extension| extension == "jar")
            && path
                .to_str()
                .is_some_and(|text| !text.contains(char::is_control))
            && !roots.iter().any(|root| path.starts_with(root))
    };
    ensure!(outside(path), "Invalid Spring Tools installation");
    let resolved = fs.canonicalize(path).await?;
    ensure!(
        outside(&resolved) && fs.is_file(&resolved).await,
        "Invalid Spring Tools JAR"
    );
    for root in roots {
        ensure!(
            !resolved.starts_with(fs.canonicalize(root).await?),
            "Spring Tools must be installed outside the workspace"
        );
    }
    Ok(resolved)
}

/// Run inside the user settings writer. The chooser may have been open while
/// another window changed the binding or added unrelated language options.
pub fn update_server_jar(
    settings: &mut settings::SettingsContent,
    previous: Option<&Path>,
    selected: Option<&Path>,
) -> Result<()> {
    let config = settings
        .project
        .lsp
        .0
        .get("spring-boot")
        .and_then(|server| server.settings.as_ref());
    ensure!(
        config.is_none_or(|value| value.is_object()
            && value
                .get("server_jar")
                .is_none_or(|jar| jar.is_string() || jar.is_null()))
            && configured_server_jar(settings) == previous,
        "Spring Tools binding changed"
    );
    if let Some(path) = selected {
        let path = path.to_str().context("Invalid Spring Tools JAR path")?;
        let entry = settings
            .project
            .lsp
            .0
            .entry("spring-boot".into())
            .or_default();
        let config = entry.settings.get_or_insert_with(|| serde_json::json!({}));
        config["server_jar"] = Value::String(path.to_owned());
    } else if let Some(config) = settings
        .project
        .lsp
        .0
        .get_mut("spring-boot")
        .and_then(|server| server.settings.as_mut())
        .and_then(Value::as_object_mut)
    {
        config.remove("server_jar");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn spring_setup_preserves_unrecognized_settings_and_conflicting_bindings() -> Result<()> {
        let mut user = settings::SettingsContent::default();
        let path = Path::new(util::path!("/tools/spring.jar"));
        for existing in [
            serde_json::json!(["other"]),
            serde_json::json!({"server_jar":123}),
            serde_json::json!({"server_jar":"next.jar","other":true}),
        ] {
            user.project
                .lsp
                .0
                .entry("spring-boot".into())
                .or_default()
                .settings = Some(existing.clone());
            assert!(update_server_jar(&mut user, None, Some(path)).is_err());
            assert_eq!(
                user.project
                    .lsp
                    .0
                    .get("spring-boot")
                    .and_then(|entry| entry.settings.as_ref()),
                Some(&existing)
            );
        }
        user.project
            .lsp
            .0
            .entry("spring-boot".into())
            .or_default()
            .settings = Some(serde_json::json!({"other":true}));
        update_server_jar(&mut user, None, Some(path))?;
        assert_eq!(configured_server_jar(&user), Some(path));
        update_server_jar(&mut user, Some(path), None)?;
        assert_eq!(
            user.project
                .lsp
                .0
                .get("spring-boot")
                .and_then(|entry| entry.settings.as_ref()),
            Some(&serde_json::json!({"other":true}))
        );
        Ok(())
    }

    #[test]
    fn spring_documents_cannot_cross_nested_worktrees() {
        let root = Path::new(util::path!("/workspace"));
        let child = root.join("child");
        let file = child.join("src/main/resources/application.yml");
        assert!(!owned_path(root, std::slice::from_ref(&child), &file));
        assert!(owned_path(&child, &[root.to_owned()], &file));
        assert!(!owned_path(root, &[], &root.join("../external/App.java")));
        assert!(!owned_path(root, &[root.to_owned()], &file));
    }
}
