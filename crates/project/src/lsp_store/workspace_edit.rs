mod disk;
mod document;

use super::{LspStore, LspStoreEvent, ServiceDocument, generated_java::JavaWriteGuard};
use crate::{
    ProjectPath, ProjectTransaction,
    buffer_store::BufferStore,
    trusted_worktrees::{TrustedWorktrees, WorktreeTrustVersion},
    worktree_store::WorktreeStore,
};
use anyhow::{Context as _, Result, anyhow, bail, ensure};
use collections::{HashMap, HashSet};
use disk::{Journal, Kind};
use document::DocumentPlan;
use fs::Fs;
use futures::channel::oneshot;
use gpui::{App, AppContext as _, AsyncApp, Entity};
use language::Buffer;
use lsp::{DocumentChangeOperation as Operation, LanguageServer, ResourceOp, Uri};
use postage::prelude::Stream as _;
use settings::Settings as _;
use sha2::{Digest as _, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    sync::Arc,
};
use util::paths::{PathStyle, UrlExt as _};
use worktree::{File, Worktree, WorktreeSettings};

#[derive(Clone, PartialEq)]
struct Owner {
    location: ProjectPath,
    tree: Entity<Worktree>,
    access: Option<WorktreeTrustVersion>,
}

#[derive(Clone, PartialEq)]
struct Target {
    primary: Owner,
    other_roots: Vec<Owner>,
    root: Arc<Path>,
}

impl Target {
    fn owners(&self) -> impl Iterator<Item = &Owner> {
        std::iter::once(&self.primary).chain(&self.other_roots)
    }

    fn capture(
        trees: &Entity<WorktreeStore>,
        buffers: &Entity<BufferStore>,
        path: &Path,
        resource: bool,
        cx: &App,
    ) -> Result<Self> {
        // A module can be open both on its own and inside a larger project.
        // Keep the existing editor, but reserve and verify every matching root.
        let mut primary = None;
        let mut other_roots = Vec::new();
        let mut has_editor = false;
        for tree in trees.read(cx).worktrees() {
            let worktree = tree.read(cx);
            let Ok(relative) = path.strip_prefix(worktree.abs_path().as_ref()) else {
                continue;
            };
            let relative = util::rel_path::RelPath::new(relative, PathStyle::local())?.into_arc();
            let location = ProjectPath {
                worktree_id: worktree.id(),
                path: relative,
            };
            let open = buffers.read(cx).get_by_path(&location).is_some();
            ensure!(
                worktree.is_local()
                    && worktree.is_visible()
                    && (!location.path.is_empty() || (!resource && worktree.is_single_file()))
                    && worktree.absolutize(&location.path) == path,
                "Workspace edit needs a local file in this project"
            );
            let access = TrustedWorktrees::try_get_global(cx)
                .map(|trust| {
                    trust
                        .read(cx)
                        .worktree_trust_version(trees, location.worktree_id, cx)
                        .context("Workspace edit requires a trusted project")
                })
                .transpose()?;
            let settings = WorktreeSettings::get(Some((&location).into()), cx);
            ensure!(
                !settings.is_path_excluded(&location.path)
                    && !settings.is_path_private(&location.path)
                    && !settings.is_std_path_read_only(path)
                    && location.path.ancestors().all(|part| {
                        !crate::project_view::entry_is_read_only(location.worktree_id, part, cx)
                            && worktree.entry_for_path(part).is_none_or(|entry| {
                                !entry.is_private
                                    && !entry.is_external
                                    && !entry.is_fifo
                                    && entry.canonical_path.is_none()
                            })
                    }),
                "Workspace edit would change a private, linked, excluded or read-only path"
            );
            ensure!(
                !open || !has_editor,
                "The same file is open through multiple project roots"
            );
            has_editor |= open;
            let owner = Owner {
                location,
                tree,
                access,
            };
            if open || primary.is_none() {
                other_roots.extend(primary.replace(owner));
            } else {
                other_roots.push(owner);
            }
        }
        let primary = primary.context("Workspace edit is outside the project")?;
        let root = primary.tree.read(cx).abs_path();
        Ok(Self {
            primary,
            other_roots,
            root,
        })
    }
}

enum Resource {
    Create {
        path: PathBuf,
        directory: bool,
        overwrite: bool,
    },
    Rename {
        source: PathBuf,
        target: PathBuf,
        overwrite: bool,
    },
    Delete {
        path: PathBuf,
        recursive: bool,
    },
    Save {
        path: PathBuf,
        bytes: Vec<u8>,
    },
}

impl Resource {
    fn paths(&self) -> impl Iterator<Item = &Path> {
        let (path, destination) = match self {
            Self::Create { path, .. } | Self::Delete { path, .. } | Self::Save { path, .. } => {
                (path, None)
            }
            Self::Rename { source, target, .. } => (source, Some(target)),
        };
        std::iter::once(path)
            .chain(destination)
            .map(PathBuf::as_path)
    }
}

enum Origin {
    Existing(PathBuf),
    Created(Kind),
    Removed,
}

#[derive(Clone, Copy, PartialEq)]
struct DocumentFormat {
    line_ending: text::LineEnding,
    encoding: &'static encoding_rs::Encoding,
    has_bom: bool,
}

impl DocumentFormat {
    fn capture(document: &Buffer) -> Self {
        Self {
            line_ending: document.line_ending(),
            encoding: document.encoding(),
            has_bom: document.has_bom(),
        }
    }

    fn digest(self, text: &text::Rope) -> Result<[u8; 32]> {
        if self.encoding == encoding_rs::UTF_8 && self.line_ending == text::LineEnding::Unix {
            let mut digest = Sha256::new();
            if self.has_bom {
                digest.update(b"\xef\xbb\xbf");
            }
            for chunk in text.chunks() {
                digest.update(chunk.as_bytes());
            }
            Ok(digest.finalize().into())
        } else {
            Ok(Sha256::digest(self.encode(text.to_string())?).into())
        }
    }

    fn encode(self, mut text: String) -> Result<Vec<u8>> {
        if self.line_ending == text::LineEnding::Windows {
            text = text.replace('\n', "\r\n");
        }
        if self.encoding != encoding_rs::UTF_8
            && self.encoding != encoding_rs::UTF_16LE
            && self.encoding != encoding_rs::UTF_16BE
        {
            let (bytes, _, lossy) = self.encoding.encode(&text);
            ensure!(
                !lossy,
                "Workspace edit cannot be saved in {}",
                self.encoding.name()
            );
            return Ok(bytes.into_owned());
        }
        Ok(file_content::encode_text(text, self.encoding, self.has_bom))
    }
}

struct WorkingDocument {
    buffer: Entity<Buffer>,
    source: Option<PathBuf>,
    identity: Option<ServiceDocument>,
    version: clock::Global,
    saved: clock::Global,
    saved_mtime: Option<fs::MTime>,
    format: DocumentFormat,
    text: DocumentPlan,
    // The last actual rename is a save point. Edits ordered after it remain
    // unsaved even though the whole operation has only one undo entry.
    save_at: Option<usize>,
}

impl WorkingDocument {
    fn capture(
        buffer: Entity<Buffer>,
        source: Option<PathBuf>,
        store: &LspStore,
        cx: &App,
    ) -> Result<Self> {
        let identity = if source.is_some() {
            Some(
                store
                    .service_document(&buffer, cx)
                    .context("Workspace document is no longer available")?,
            )
        } else {
            None
        };
        let document = buffer.read(cx);
        ensure!(
            !document.read_only() && !document.has_conflict(),
            "Cannot edit a read-only or conflicting document"
        );
        store.check_generated_java_buffer(&buffer, cx)?;
        let version = document.version();
        let saved = document.saved_version().clone();
        let saved_mtime = document.saved_mtime();
        let format = DocumentFormat::capture(document);
        let text = DocumentPlan::new(document.as_rope().clone());
        let save_at = source.is_none().then_some(0);
        Ok(Self {
            buffer,
            source,
            identity,
            version,
            saved,
            saved_mtime,
            format,
            text,
            save_at,
        })
    }

    fn validate(&self, store: &LspStore, cx: &App) -> Result<()> {
        let buffer = self.buffer.read(cx);
        ensure!(
            !buffer.read_only()
                && !buffer.has_conflict()
                && buffer.version() == self.version
                && buffer.saved_version() == &self.saved
                && buffer.saved_mtime() == self.saved_mtime
                && DocumentFormat::capture(buffer) == self.format
                && (self.source.is_none()
                    || store.service_document(&self.buffer, cx) == self.identity),
            "A workspace document changed while the edit was pending"
        );
        store.check_generated_java_buffer(&self.buffer, cx)
    }

    fn publish_text(
        &self,
        record: bool,
        cx: &mut App,
    ) -> (Option<language::Transaction>, Option<clock::Global>) {
        self.buffer.update(cx, |buffer, cx| {
            let mut saved = (self.save_at == Some(0)).then(|| buffer.version());
            if self.text.batches().iter().all(Vec::is_empty) {
                return (None, self.save_at.map(|_| buffer.version()));
            }
            buffer.finalize_last_transaction();
            buffer.start_transaction();
            for (index, batch) in self.text.batches().iter().enumerate() {
                if !batch.is_empty() {
                    buffer.edit(batch.iter().cloned(), None, cx);
                }
                if self.save_at == Some(index + 1) {
                    saved = Some(buffer.version());
                }
            }
            let transaction = buffer.end_transaction(cx).and_then(|id| {
                buffer.finalize_last_transaction();
                if record {
                    buffer.get_transaction(id).cloned()
                } else {
                    buffer.forget_transaction(id)
                }
            });
            (transaction, saved)
        })
    }
}

struct Plan {
    store: Entity<LspStore>,
    server: Arc<LanguageServer>,
    trees: Entity<WorktreeStore>,
    buffers: Entity<BufferStore>,
    fs: Arc<dyn Fs>,
    guard: JavaWriteGuard,
    targets: BTreeMap<PathBuf, Target>,
    // A skipped resource (ignoreIfExists) does not claim its buffer.
    // Preserve the initial refusal, but only report it for an actual edit.
    inputs: HashMap<PathBuf, Result<WorkingDocument>>,
    documents: BTreeMap<PathBuf, WorkingDocument>,
    retired: Vec<WorkingDocument>,
    resources: Vec<Resource>,
    verify_disk: bool,
    descendants: BTreeSet<PathBuf>,
    reservations: HashSet<ProjectPath>,
    journal: Journal,
}

fn file_path(uri: &Uri) -> Result<PathBuf> {
    ensure!(uri.scheme() == "file", "Workspace edits require file URIs");
    let path = uri
        .to_file_path_ext(PathStyle::local())
        .map_err(|()| anyhow!("Invalid workspace edit path"))?;
    ensure!(
        path.is_absolute()
            && !path
                .components()
                .any(|part| matches!(part, std::path::Component::ParentDir)),
        "Invalid workspace edit path"
    );
    Ok(path)
}

impl Plan {
    async fn prepare(
        store: Entity<LspStore>,
        server: Arc<LanguageServer>,
        operations: Vec<Operation>,
        cx: &mut AsyncApp,
    ) -> Result<Self> {
        let (trees, buffers, fs, roots) = store.read_with(cx, |store, cx| {
            let local = store
                .as_local()
                .context("Workspace edit needs a local language server")?;
            let roots = store
                .worktree_store
                .read(cx)
                .worktrees()
                .filter_map(|tree| {
                    let tree = tree.read(cx);
                    (tree.is_local() && tree.is_visible() && !tree.is_single_file())
                        .then(|| tree.abs_path().to_path_buf())
                })
                .collect();
            anyhow::Ok((
                store.worktree_store.clone(),
                store.buffer_store.clone(),
                local.fs.clone(),
                roots,
            ))
        })?;
        let mut targets = BTreeMap::new();
        // Keep generated-source diagnostics authoritative without delaying
        // the initial snapshots until after the asynchronous alias checks.
        let inputs = Self::pin_open_documents(&store, &operations, &mut targets, cx);
        let guard =
            LspStore::check_generated_java_workspace_edit(&store, &operations, fs.as_ref(), cx)
                .await?;
        let mut journal = Journal::new(fs.clone(), roots);
        journal.set_path_filter({
            let trees = trees.clone();
            let buffers = buffers.clone();
            let cx = cx.clone();
            move |path| {
                trees.read_with(&cx, |_, cx| {
                    Target::capture(&trees, &buffers, path, true, cx).is_ok()
                })
            }
        });
        let mut plan = Self {
            store,
            server,
            trees,
            buffers,
            fs,
            guard,
            journal,
            targets,
            inputs: inputs?,
            documents: BTreeMap::new(),
            retired: Vec::new(),
            resources: Vec::new(),
            descendants: BTreeSet::new(),
            reservations: HashSet::default(),
            verify_disk: operations.len() > 1
                || matches!(operations.first(), Some(Operation::Op(_))),
        };
        let mut operations = operations.into_iter().peekable();
        while let Some(operation) = operations.next() {
            match operation {
                Operation::Edit(edit) => {
                    // Only adjacent text operations may share the read phase.
                    // Never resolve a URI across an intervening resource change.
                    let mut batch = vec![(file_path(&edit.text_document.uri)?, edit)];
                    while batch.len() < 8 && matches!(operations.peek(), Some(Operation::Edit(_))) {
                        if let Some(Operation::Edit(edit)) = operations.next() {
                            batch.push((file_path(&edit.text_document.uri)?, edit));
                        }
                    }
                    plan.load_documents(&batch, cx).await?;
                    for (path, edit) in batch {
                        plan.edit(&path, edit, cx).await?;
                    }
                }
                Operation::Op(ResourceOp::Create(create)) => plan.create(create, cx).await?,
                Operation::Op(ResourceOp::Rename(rename)) => plan.rename(rename, cx).await?,
                Operation::Op(ResourceOp::Delete(delete)) => plan.delete(delete, cx).await?,
            }
        }
        plan.inputs.clear();
        let affected = plan
            .resources
            .iter()
            .flat_map(Resource::paths)
            .chain(plan.documents.keys().map(PathBuf::as_path))
            .chain(
                plan.documents
                    .values()
                    .chain(&plan.retired)
                    .filter_map(|document| document.source.as_deref()),
            )
            .collect::<HashSet<_>>();
        plan.targets
            .retain(|path, _| affected.contains(path.as_path()));
        if !plan.resources.is_empty() {
            plan.collect_descendants()?;
            plan.reservations.extend(
                plan.targets
                    .values()
                    .flat_map(Target::owners)
                    .map(|owner| owner.location.clone()),
            );
        }
        Ok(plan)
    }

    fn pin_open_documents(
        store: &Entity<LspStore>,
        operations: &[Operation],
        targets: &mut BTreeMap<PathBuf, Target>,
        cx: &AsyncApp,
    ) -> Result<HashMap<PathBuf, Result<WorkingDocument>>> {
        // Pin all affected editors before the first await. A versionless edit
        // for the last document still refers to the text before the request.
        store.read_with(cx, |store, cx| {
            let buffers = store.buffer_store.read(cx);
            let mut inputs = HashMap::default();
            let mut subtrees = HashSet::default();
            let mut pin = |uri: &Uri, resource: bool| -> Result<()> {
                let path = file_path(uri)?;
                if targets.contains_key(&path) && !resource {
                    return Ok(());
                }
                let target = Target::capture(
                    &store.worktree_store,
                    &store.buffer_store,
                    &path,
                    resource,
                    cx,
                )?;
                let owner = &target.primary;
                if let Some(buffer) = buffers.get_by_path(&owner.location) {
                    let document = WorkingDocument::capture(buffer, Some(path.clone()), store, cx);
                    inputs.insert(path.clone(), document);
                }
                if resource
                    && owner
                        .tree
                        .read(cx)
                        .entry_for_path(&owner.location.path)
                        .is_none_or(|entry| entry.is_dir())
                {
                    subtrees.insert(path.clone());
                }
                targets.insert(path, target);
                Ok(())
            };
            for operation in operations {
                match operation {
                    Operation::Edit(edit) => pin(&edit.text_document.uri, false)?,
                    Operation::Op(ResourceOp::Create(create)) => pin(&create.uri, true)?,
                    Operation::Op(ResourceOp::Delete(delete)) => pin(&delete.uri, true)?,
                    Operation::Op(ResourceOp::Rename(rename)) => {
                        pin(&rename.old_uri, true)?;
                        pin(&rename.new_uri, true)?;
                    }
                }
            }
            if !subtrees.is_empty() {
                for buffer in buffers.buffers() {
                    let Some(file) = File::from_dyn(buffer.read(cx).file()) else {
                        continue;
                    };
                    let path = file.worktree.read(cx).absolutize(&file.path);
                    if !targets.contains_key(&path)
                        && path
                            .ancestors()
                            .skip(1)
                            .any(|ancestor| subtrees.contains(ancestor))
                    {
                        let document =
                            WorkingDocument::capture(buffer, Some(path.clone()), store, cx);
                        ensure!(
                            inputs.insert(path, document).is_none(),
                            "The same file is open through multiple project roots"
                        );
                    }
                }
            }
            Ok(inputs)
        })
    }

    async fn load_documents(
        &mut self,
        edits: &[(PathBuf, lsp::TextDocumentEdit)],
        cx: &mut AsyncApp,
    ) -> Result<()> {
        let mut pending = BTreeMap::new();
        for (path, _) in edits {
            if self.documents.contains_key(path) {
                continue;
            }
            let Origin::Existing(source) = self.origin(path) else {
                continue;
            };
            if self.inputs.contains_key(&source) || pending.contains_key(&source) {
                continue;
            }
            self.target(path, false, cx)?;
            let owner = self.target(&source, false, cx)?.primary;
            if !owner.tree.read_with(cx, |tree, _| {
                tree.entry_for_path(&owner.location.path)
                    .is_some_and(|entry| entry.is_file())
            }) {
                ensure!(
                    self.fs.is_file(&source).await,
                    "A text edit refers to a missing document"
                );
            }
            let load = self.buffers.update(cx, |store, cx| {
                store.open_for_text(owner.location.clone(), cx)
            });
            pending.insert(source, (owner.location, load));
        }
        for (source, (location, load)) in pending {
            let buffer = load.await?;
            let document = self.store.read_with(cx, |store, cx| {
                let live = buffer.read(cx);
                ensure!(
                    !live.has_unsaved_edits()
                        && live.file().is_some_and(|file| file.disk_state().exists()
                            && ProjectPath::from_file(file.as_ref(), cx) == location),
                    "Document changed while opening"
                );
                WorkingDocument::capture(buffer, Some(source.clone()), store, cx)
            })?;
            self.inputs.insert(source, Ok(document));
        }
        Ok(())
    }

    // Include closed children at every intermediate name. A later move can
    // take a newly created file through a directory with narrower permissions.
    fn collect_descendants(&mut self) -> Result<()> {
        let mut live = self.journal.initial_tree();
        for resource in &self.resources {
            let (source, destination) = match resource {
                Resource::Create { path, .. } => {
                    live.insert(path.clone());
                    continue;
                }
                Resource::Save { .. } => continue,
                Resource::Rename { source, target, .. } => (source, Some(target)),
                Resource::Delete { path, .. } => (path, None),
            };
            let subtree = live
                .range(source.clone()..)
                .take_while(|path| path.starts_with(source))
                .cloned()
                .collect::<Vec<_>>();
            for path in subtree {
                live.remove(&path);
                if path != *source {
                    self.descendants.insert(path.clone());
                }
                if let Some(destination) = destination {
                    let projected = if path == *source {
                        destination.clone()
                    } else {
                        let projected = destination.join(path.strip_prefix(source)?);
                        self.descendants.insert(projected.clone());
                        projected
                    };
                    live.insert(projected);
                }
            }
        }
        // Retiring a buffer leaves its editor open as a deleted document.
        // It cannot retain a writable handle to another document's new name.
        for original in self
            .retired
            .iter()
            .filter_map(|document| document.source.as_ref())
        {
            ensure!(
                !live.contains(original),
                "A deleted document's path was reused during the edit"
            );
        }
        Ok(())
    }

    fn target(&mut self, path: &Path, resource: bool, cx: &AsyncApp) -> Result<Target> {
        let target =
            cx.update(|cx| Target::capture(&self.trees, &self.buffers, path, resource, cx))?;
        if let Some(previous) = self.targets.get(path) {
            ensure!(*previous == target, "Workspace edit target changed");
        } else {
            self.targets.insert(path.to_path_buf(), target.clone());
        }
        Ok(target)
    }

    // Resolve logical names against the ordered prefix without exposing a
    // temporary file, a partially renamed tree or a premature editor event.
    fn origin(&self, path: &Path) -> Origin {
        let mut source = path.to_path_buf();
        for step in self.resources.iter().rev() {
            match step {
                Resource::Rename {
                    source: old,
                    target,
                    ..
                } => {
                    if let Ok(suffix) = source.strip_prefix(target) {
                        source = if suffix.as_os_str().is_empty() {
                            old.clone()
                        } else {
                            old.join(suffix)
                        };
                    } else if source.starts_with(old) {
                        return Origin::Removed;
                    }
                }
                Resource::Create {
                    path, directory, ..
                } if source == *path => {
                    return Origin::Created(if *directory {
                        Kind::Directory
                    } else {
                        Kind::File
                    });
                }
                Resource::Create { path, .. } | Resource::Delete { path, .. }
                    if source.starts_with(path) =>
                {
                    return Origin::Removed;
                }
                _ => {}
            }
        }
        Origin::Existing(source)
    }

    async fn kind(&mut self, path: &Path) -> Result<Kind> {
        let original = self.journal.observe(path).await?;
        match self.origin(path) {
            Origin::Existing(source) if source != path => self.journal.observe(&source).await,
            Origin::Existing(_) => Ok(original),
            Origin::Created(kind) => Ok(kind),
            Origin::Removed => Ok(Kind::Missing),
        }
    }

    async fn parents(&mut self, path: &Path, root: &Path, cx: &AsyncApp) -> Result<()> {
        let mut ancestors = path
            .ancestors()
            .skip(1)
            .take_while(|parent| *parent != root)
            .collect::<Vec<_>>();
        while let Some(parent) = ancestors.pop() {
            let missing = match self.origin(parent) {
                Origin::Created(Kind::Directory) => false,
                Origin::Created(_) => bail!("A workspace edit parent is not a directory"),
                Origin::Removed => true,
                Origin::Existing(source) => match self.fs.metadata(&source).await? {
                    Some(metadata) => {
                        ensure!(
                            metadata.is_dir && !metadata.is_symlink,
                            "Workspace edit needs an unlinked directory"
                        );
                        false
                    }
                    None => true,
                },
            };
            if missing {
                self.target(parent, true, cx)?;
                self.journal.observe(parent).await?;
                self.resources.push(Resource::Create {
                    path: parent.to_path_buf(),
                    directory: true,
                    overwrite: false,
                });
            }
        }
        Ok(())
    }

    fn open_paths(&self, path: &Path, cx: &AsyncApp) -> Vec<PathBuf> {
        self.buffers.read_with(cx, |store, cx| {
            store
                .buffers()
                .filter_map(|buffer| {
                    let file = File::from_dyn(buffer.read(cx).file())?;
                    let current = file.worktree.read(cx).absolutize(&file.path);
                    current.starts_with(path).then_some(current)
                })
                .collect()
        })
    }

    async fn document(
        &mut self,
        path: &Path,
        allow_new: bool,
        cx: &mut AsyncApp,
    ) -> Result<&mut WorkingDocument> {
        if !self.documents.contains_key(path) {
            self.target(path, false, cx)?;
            let document = match self.origin(path) {
                Origin::Existing(source) => {
                    let original = self.target(&source, false, cx)?;
                    let ready = self
                        .inputs
                        .remove(&source)
                        .context("An affected document opened while the edit was pending")??;
                    self.store.read_with(cx, |store, cx| {
                        ready.validate(store, cx)?;
                        let buffers = self.buffers.read(cx);
                        ensure!(
                            buffers.get_by_path(&original.primary.location).as_ref()
                                == Some(&ready.buffer)
                                && !buffers.reserved(&ready.buffer, cx),
                            "A workspace document is being refactored or was moved"
                        );
                        Ok::<_, anyhow::Error>(())
                    })?;
                    ready
                }
                Origin::Created(Kind::File) if allow_new => {
                    let buffer = cx.update(BufferStore::new_edit_buffer);
                    self.store.read_with(cx, |store, cx| {
                        WorkingDocument::capture(buffer, None, store, cx)
                    })?
                }
                _ => bail!("A text edit refers to a deleted document or directory"),
            };
            if self.verify_disk
                && let Some(source) = &document.source
                && self
                    .targets
                    .get(source)
                    .is_some_and(|target| !target.primary.location.path.is_empty())
            {
                let kind = self.journal.observe(source).await?;
                let saved = document.buffer.read_with(cx, |buffer, _| {
                    if buffer
                        .file()
                        .is_some_and(|file| file.disk_state() == language::DiskState::New)
                    {
                        None
                    } else {
                        Some(if buffer.has_unsaved_edits() {
                            buffer.rope_for_version(&document.saved)
                        } else {
                            buffer.as_rope().clone()
                        })
                    }
                });
                if let Some(saved) = saved {
                    let format = document.format;
                    let digest = cx
                        .background_spawn({
                            let saved = saved.clone();
                            async move { format.digest(&saved) }
                        })
                        .await?;
                    if self.journal.original_digest(source) != Some(digest) {
                        // Buffers normalize CRLF and bare CR on load. A mixed
                        // file cannot round-trip through a single line ending.
                        // Still require its original mtime and byte digest.
                        let original = self
                            .journal
                            .original_bytes(source, document.saved_mtime)
                            .await?;
                        cx.background_spawn(async move {
                            let mut decoded = file_content::decode_text(original)?;
                            ensure!(
                                decoded.encoding == format.encoding
                                    && decoded.has_bom == format.has_bom
                                    && text::LineEnding::detect(&decoded.text)
                                        == format.line_ending,
                                "Workspace document encoding or line endings changed"
                            );
                            text::LineEnding::normalize(&mut decoded.text);
                            ensure!(
                                saved.to_string() == decoded.text,
                                "Workspace document was modified on disk"
                            );
                            anyhow::Ok(())
                        })
                        .await?;
                    }
                } else {
                    ensure!(kind == Kind::Missing, "New document already exists on disk");
                }
            }
            self.documents.insert(path.to_owned(), document);
        }
        self.documents
            .get_mut(path)
            .context("Missing workspace document")
    }

    async fn edit(
        &mut self,
        path: &Path,
        edit: lsp::TextDocumentEdit,
        cx: &mut AsyncApp,
    ) -> Result<()> {
        let store = self.store.clone();
        let server_id = self.server.server_id();
        let document = self.document(path, true, cx).await?;
        if let Some(version) = edit.text_document.version {
            ensure!(
                document.text.batches().is_empty() || version == 0 && document.source.is_none(),
                "A document version was reused after an edit"
            );
            let snapshot = store.update(cx, |store, cx| {
                store
                    .as_local_mut()
                    .context("Language server unavailable")?
                    .buffer_snapshot_for_lsp_version(&document.buffer, server_id, Some(version), cx)
            })?;
            ensure!(
                snapshot.version == document.version,
                "Workspace edit targets a stale document version"
            );
        }
        let mut text = std::mem::take(&mut document.text);
        document.text = cx
            .background_spawn(async move {
                text.stage(edit.edits)?;
                anyhow::Ok(text)
            })
            .await?;
        Ok(())
    }

    async fn create(&mut self, create: lsp::CreateFile, cx: &mut AsyncApp) -> Result<()> {
        let directory = create.uri.as_str().ends_with('/');
        let path = file_path(&create.uri)?;
        let target = self.target(&path, true, cx)?;
        let options = create.options.as_ref();
        let overwrite = options
            .and_then(|options| options.overwrite)
            .unwrap_or(false);
        let current = self.kind(&path).await?;
        if current != Kind::Missing {
            if !overwrite
                && options
                    .and_then(|options| options.ignore_if_exists)
                    .unwrap_or(false)
            {
                return Ok(());
            }
            if directory && current == Kind::Directory {
                return Ok(());
            }
            ensure!(
                overwrite && !directory && current == Kind::File,
                "Workspace edit destination already exists"
            );
        }
        self.parents(&path, &target.root, cx).await?;
        if let Some(index) = self
            .retired
            .iter()
            .position(|document| document.source.as_deref() == Some(&path))
        {
            ensure!(!directory, "Cannot replace an open file with a directory");
            let original = self.retired.remove(index);
            self.documents.insert(path.clone(), original);
        }
        if self.documents.contains_key(&path) || self.has_open_at(&path, cx) {
            let document = self.document(&path, true, cx).await?;
            ensure!(
                !document
                    .buffer
                    .read_with(cx, |buffer, _| buffer.has_unsaved_edits()),
                "Cannot replace an unsaved document"
            );
            let end = language::point_to_lsp(document.text.text().max_point_utf16());
            document
                .text
                .stage(vec![lsp::Edit::Plain(lsp::TextEdit::new(
                    lsp::Range::new(lsp::Position::default(), end),
                    String::new(),
                ))])?;
            document.save_at = Some(document.text.batches().len());
        }
        self.resources.push(Resource::Create {
            path,
            directory,
            overwrite,
        });
        Ok(())
    }

    fn has_open_at(&self, path: &Path, cx: &AsyncApp) -> bool {
        match self.origin(path) {
            Origin::Existing(source) => !self.open_paths(&source, cx).is_empty(),
            _ => false,
        }
    }

    async fn capture_open_sources(&mut self, path: &Path, cx: &mut AsyncApp) -> Result<()> {
        let Origin::Existing(source) = self.origin(path) else {
            return Ok(());
        };
        for original in self.open_paths(&source, cx) {
            let relative = original.strip_prefix(&source)?;
            let current = if relative.as_os_str().is_empty() {
                path.to_owned()
            } else {
                path.join(relative)
            };
            if !matches!(self.origin(&current), Origin::Existing(location) if location==original) {
                continue;
            }
            self.document(&current, false, cx).await?;
        }
        Ok(())
    }

    async fn rename(&mut self, rename: lsp::RenameFile, cx: &mut AsyncApp) -> Result<()> {
        let source = file_path(&rename.old_uri)?;
        let target = file_path(&rename.new_uri)?;
        self.target(&source, true, cx)?;
        let destination = self.target(&target, true, cx)?;
        let source_kind = self.kind(&source).await?;
        ensure!(
            source_kind != Kind::Missing,
            "Workspace edit source does not exist"
        );
        if source == target {
            return Ok(());
        }
        ensure!(
            !target.starts_with(&source) && !source.starts_with(&target),
            "Cannot move a resource into itself"
        );
        let options = rename.options.as_ref();
        let overwrite = options
            .and_then(|options| options.overwrite)
            .unwrap_or(false);
        let destination_kind = self.kind(&target).await?;
        if destination_kind != Kind::Missing {
            if !overwrite
                && options
                    .and_then(|options| options.ignore_if_exists)
                    .unwrap_or(false)
            {
                return Ok(());
            }
            ensure!(
                overwrite && source_kind == destination_kind,
                "Workspace edit would overwrite another resource"
            );
            ensure!(
                destination_kind != Kind::Directory || self.empty_directory(&target).await?,
                "Cannot replace a nonempty directory"
            );
        }
        ensure!(
            !self.has_open_at(&target, cx)
                && !self.retired.iter().any(|document| document
                    .source
                    .as_ref()
                    .is_some_and(|path| path.starts_with(&target)))
                && !self.documents.keys().any(|file| file.starts_with(&target)),
            "Close the destination document before replacing it"
        );
        self.parents(&target, &destination.root, cx).await?;
        self.capture_open_sources(&source, cx).await?;
        let moved = self
            .documents
            .keys()
            .filter(|path| path.starts_with(&source))
            .cloned()
            .collect::<Vec<_>>();
        for old in moved {
            let mut document = self
                .documents
                .remove(&old)
                .context("Missing rename source")?;
            let next = if old == source {
                target.clone()
            } else {
                target.join(old.strip_prefix(&source)?)
            };
            self.target(&next, true, cx)?;
            let initial_save = old == source
                && document.save_at.is_none()
                && document
                    .buffer
                    .read_with(cx, |buffer, _| buffer.has_unsaved_edits());
            let changes_since_save = document
                .text
                .batches()
                .iter()
                .skip(document.save_at.unwrap_or_default())
                .any(|batch| !batch.is_empty());
            if initial_save || changes_since_save {
                let format = document.format;
                let text = document.text.text().clone();
                let bytes = cx
                    .background_spawn(async move { format.encode(text.to_string()) })
                    .await?;
                self.resources.push(Resource::Save { path: old, bytes });
                document.save_at = Some(document.text.batches().len());
            }
            self.documents.insert(next, document);
        }
        self.resources.push(Resource::Rename {
            source,
            target,
            overwrite,
        });
        Ok(())
    }

    async fn empty_directory(&self, path: &Path) -> Result<bool> {
        if self.resources.iter().any(|resource| {
            let candidate = match resource {
                Resource::Create { path, .. } => path,
                Resource::Rename { target, .. } => target,
                _ => return false,
            };
            candidate.parent() == Some(path) && !matches!(self.origin(candidate), Origin::Removed)
        }) {
            return Ok(false);
        }
        if let Origin::Existing(source) = self.origin(path)
            && !self.journal.is_empty_directory(&source)
        {
            let mut entries = self.fs.read_dir(&source).await?;
            while let Some(child) = futures::StreamExt::next(&mut entries).await {
                let child = child?;
                let name = child.file_name().context("Invalid directory child")?;
                if !matches!(self.origin(&path.join(name)), Origin::Removed) {
                    return Ok(false);
                }
            }
        }
        Ok(true)
    }

    async fn delete(&mut self, delete: lsp::DeleteFile, cx: &mut AsyncApp) -> Result<()> {
        let path = file_path(&delete.uri)?;
        self.target(&path, true, cx)?;
        let options = delete.options.as_ref();
        let current = self.kind(&path).await?;
        if current == Kind::Missing
            && options
                .and_then(|options| options.ignore_if_not_exists)
                .unwrap_or(false)
        {
            return Ok(());
        }
        ensure!(
            current != Kind::Missing,
            "Workspace edit cannot delete a missing resource"
        );
        let recursive = options
            .and_then(|options| options.recursive)
            .unwrap_or(false);
        ensure!(
            recursive || current != Kind::Directory || self.empty_directory(&path).await?,
            "Directory is not empty"
        );
        self.capture_open_sources(&path, cx).await?;
        let deleted = self
            .documents
            .keys()
            .filter(|document| document.starts_with(&path))
            .cloned()
            .collect::<Vec<_>>();
        for deleted in deleted {
            let document = self
                .documents
                .remove(&deleted)
                .context("Missing deleted document")?;
            ensure!(
                !document
                    .buffer
                    .read_with(cx, |buffer, _| buffer.has_unsaved_edits()),
                "Cannot delete an unsaved workspace document"
            );
            if document.source.is_some() {
                self.retired.push(document);
            }
        }
        self.resources.push(Resource::Delete { path, recursive });
        Ok(())
    }

    fn validate(&self, step: Option<&Resource>, cx: &AsyncApp) -> Result<()> {
        self.guard.check(cx)?;
        self.store.read_with(cx, |store, cx| {
            let local = store.as_local().context("Language server unavailable")?;
            let id = self.server.server_id();
            ensure!(
                local
                    .language_server_for_id(id)
                    .is_some_and(|server| Arc::ptr_eq(&server, &self.server)),
                "Language server changed during workspace edit"
            );
            ensure!(
                !local.read_only_requests.lock().contains_key(&id),
                "Workspace edits are unavailable during a read-only request"
            );
            // The full plan is checked at both commit boundaries. While
            // reservations are held, only recheck the next operation and its
            // descendants. Rewalking every directory at every step is quadratic.
            if let Some(step) = step {
                for path in step.paths() {
                    let target = self
                        .targets
                        .get(path)
                        .context("Missing workspace edit target")?;
                    ensure!(
                        *target == Target::capture(&self.trees, &self.buffers, path, true, cx)?,
                        "Workspace or permission changed during edit"
                    );
                    for child in self
                        .descendants
                        .range(path.to_owned()..)
                        .take_while(|child| child.starts_with(path))
                    {
                        Target::capture(&self.trees, &self.buffers, child, true, cx)?;
                    }
                }
                return Ok(());
            }
            for (path, target) in &self.targets {
                ensure!(
                    *target == Target::capture(&self.trees, &self.buffers, path, false, cx)?,
                    "Workspace or permission changed during edit"
                );
            }
            for path in &self.descendants {
                Target::capture(&self.trees, &self.buffers, path, true, cx)?;
            }
            if !self.reservations.is_empty() {
                let buffers = self.buffers.read(cx);
                let known = self
                    .documents
                    .values()
                    .chain(&self.retired)
                    .map(|document| document.buffer.entity_id())
                    .collect::<HashSet<_>>();
                ensure!(
                    !buffers.buffers().any(|buffer| {
                        !known.contains(&buffer.entity_id())
                            && buffer.read(cx).file().is_some_and(|file| {
                                BufferStore::path_reserved(
                                    &self.reservations,
                                    &ProjectPath::from_file(file.as_ref(), cx),
                                )
                            })
                    }),
                    "An affected document opened during workspace edit"
                );
            }
            for document in self.documents.values().chain(&self.retired) {
                document.validate(store, cx)?;
            }
            Ok(())
        })
    }

    async fn refresh(&self, cx: &AsyncApp) -> Result<()> {
        let mut paths: HashMap<Entity<Worktree>, Vec<Arc<util::rel_path::RelPath>>> =
            HashMap::default();
        for owner in self.targets.values().flat_map(Target::owners) {
            paths
                .entry(owner.tree.clone())
                .or_default()
                .push(owner.location.path.clone());
        }
        self.trees.read_with(cx, |trees, cx| {
            for path in self.journal.temporary_paths() {
                if let Some((tree, relative)) = trees.find_worktree(path, cx) {
                    paths.entry(tree).or_default().push(relative);
                }
            }
        });
        for (tree, paths) in paths {
            let mut done = tree.read_with(cx, |tree, _| {
                Ok::<_, anyhow::Error>(
                    tree.as_local()
                        .context("Worktree closed during edit")?
                        .refresh_entries_for_paths(paths),
                )
            })?;
            done.recv().await;
        }
        Ok(())
    }

    fn publish(&self, record: bool, cx: &mut AsyncApp) -> Result<ProjectTransaction> {
        self.validate(None, cx)?;
        self.store.update(cx, |store, cx| {
            let mut files = Vec::with_capacity(self.documents.len());
            for (path, document) in &self.documents {
                let changed = document.source.as_ref() != Some(path) || document.save_at.is_some();
                let file = if changed {
                    let target = self.targets.get(path).context("Missing workspace target")?;
                    let entry = target
                        .primary
                        .tree
                        .read(cx)
                        .entry_for_path(&target.primary.location.path)
                        .cloned()
                        .context("Edited file was not found after refreshing")?;
                    Some(File::for_entry(entry, target.primary.tree.clone()))
                } else {
                    None
                };
                files.push((document, file));
            }
            for (document, _) in &files {
                if document.source.is_none() {
                    self.buffers.update(cx, |buffers, cx| {
                        buffers.register_edit_buffer(document.buffer.clone(), cx)
                    })?;
                }
            }

            // All fallible operations are complete. Updating all documents in
            // one GPUI turn keeps the user's original undo and redo stacks
            // intact on failure and one transaction per document on success.
            let mut result = ProjectTransaction::default();
            for (document, file) in files {
                let buffer = &document.buffer;
                let (transaction, saved) = document.publish_text(record, cx);
                if let Some(file) = file {
                    self.buffers.update(cx, |buffers, cx| {
                        buffers.finish_edit_file(buffer.clone(), file, saved, cx)
                    });
                }
                let live = buffer.read(cx);
                if !document.text.snippets().is_empty()
                    && store.active_entry.is_some()
                    && document
                        .identity
                        .as_ref()
                        .and_then(|original| original.entry)
                        == store.active_entry
                {
                    let edits = document
                        .text
                        .snippets()
                        .iter()
                        .map(|(range, snippet)| {
                            (
                                live.anchor_after(range.start)..live.anchor_before(range.end),
                                snippet.clone(),
                            )
                        })
                        .collect();
                    cx.emit(LspStoreEvent::SnippetEdit {
                        buffer_id: live.remote_id(),
                        transaction_id: transaction
                            .as_ref()
                            .filter(|_| record)
                            .map(|change| change.id),
                        edits,
                        most_recent_edit: document.version.most_recent(),
                    });
                }
                if let Some(transaction) = transaction {
                    result.0.insert(buffer.clone(), transaction);
                }
            }
            Ok(result)
        })
    }

    async fn commit(
        &mut self,
        record: bool,
        receipt: &oneshot::Sender<Result<ProjectTransaction>>,
        cx: &mut AsyncApp,
    ) -> Result<ProjectTransaction> {
        self.validate(None, cx)?;
        self.buffers.update(cx, |buffers, _| {
            buffers.reserve_edit_paths(self.reservations.clone())
        })?;
        let result = async {
            self.journal.verify().await?;
            for step in std::mem::take(&mut self.resources) {
                ensure!(!receipt.is_canceled(), "Workspace edit cancelled");
                self.validate(Some(&step), cx)?;
                match step {
                    Resource::Create {
                        path,
                        directory,
                        overwrite,
                    } => self.journal.create(&path, directory, overwrite).await?,
                    Resource::Rename {
                        source,
                        target,
                        overwrite,
                    } => self.journal.rename(&source, &target, overwrite).await?,
                    Resource::Delete { path, recursive } => {
                        self.journal.delete(&path, recursive).await?
                    }
                    Resource::Save { path, bytes } => self.journal.write(&path, bytes).await?,
                }
            }
            self.refresh(cx).await?;
            self.journal.verify().await?;
            ensure!(!receipt.is_canceled(), "Workspace edit cancelled");
            self.publish(record, cx)
        }
        .await;
        let outcome = match result {
            Ok(transaction) => {
                if let Err(error) = self.journal.finish().await {
                    self.store.update(cx, |_, cx| {
                        cx.emit(LspStoreEvent::Notification(format!(
                            "Workspace edit applied. Backup cleanup failed: {error:#}"
                        )))
                    });
                }
                if self.journal.temporary_paths().next().is_some()
                    && let Err(error) = self.refresh(cx).await
                {
                    self.store.update(cx, |_, cx| {
                        cx.emit(LspStoreEvent::Notification(format!(
                            "Workspace edit applied. Could not refresh files: {error:#}"
                        )))
                    });
                }
                Ok(transaction)
            }
            Err(error) => {
                let rollback = self.journal.rollback().await;
                let refresh = self.refresh(cx).await;
                let incomplete = rollback.is_err() || refresh.is_err();
                let mut failure = format!("{error:#}");
                if let Err(recovery) = rollback {
                    failure.push_str(&format!(". Workspace edit recovery: {recovery:#}"));
                }
                if let Err(refresh) = refresh {
                    failure.push_str(&format!(
                        ". Could not refresh the restored files: {refresh:#}"
                    ));
                }
                if incomplete {
                    // A cancelled command has no caller to report the retained
                    // recovery copy. Its location must still reach the user.
                    self.store.update(cx, |_, cx| {
                        cx.emit(LspStoreEvent::Notification(failure.clone()))
                    });
                }
                Err(anyhow!(failure))
            }
        };
        self.buffers
            .update(cx, |buffers, cx| buffers.release_edit_paths(cx));
        outcome
    }
}

pub(super) async fn apply(
    store: Entity<LspStore>,
    operations: Vec<Operation>,
    record: bool,
    server: Arc<LanguageServer>,
    cx: &mut AsyncApp,
) -> Result<ProjectTransaction> {
    if operations.is_empty() {
        return Ok(ProjectTransaction::default());
    }
    let mut plan = Plan::prepare(store, server, operations, cx).await?;
    if plan.resources.is_empty() {
        if plan.documents.is_empty() {
            return Ok(ProjectTransaction::default());
        }
        plan.journal.verify().await?;
        return plan.publish(record, cx);
    }
    // The requester can disappear while a filesystem future is outstanding.
    // The transaction continues through rollback and releases its reservations.
    let (sender, receiver) = oneshot::channel();
    cx.spawn(async move |cx| {
        let result = plan.commit(record, &sender, cx).await;
        if let Err(Err(error)) = sender.send(result) {
            log::warn!("Cancelled workspace edit: {error:#}");
        }
    })
    .detach();
    receiver.await.context("Workspace edit interrupted")?
}
