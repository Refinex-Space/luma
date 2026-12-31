mod actions;
mod impact;
mod plan;
mod review;
mod transaction;

use crate::{
    Project, ProjectPath, Worktree, WorktreeId,
    java_project::{
        JavaPathKind, JavaProjectSnapshot, JavaRootKind, JavaSemanticState, JavaSymbol,
    },
    lsp_command::{GetCodeActions, LspCommand as _},
    project_settings::ProjectSettings,
    refactoring::disk,
};
pub use actions::{Candidate, Form, SignatureDraft, SignatureField, SignatureParameter, handles};
use anyhow::{Context as _, Result, ensure};
use gpui::{App, AppContext as _, AsyncApp, Context, Entity, Task, WeakEntity};
use language::Buffer;
use lsp::{LanguageServer, LanguageServerId};
use plan::{Change, Input, Plan};
use review::PreviewSource;
pub use review::{RelatedTest, RelatedTests};
use serde_json::Value;
use settings::Settings as _;
use std::{
    collections::{BTreeMap, BTreeSet},
    ops::Range,
    path::{Path, PathBuf},
    sync::{Arc, Weak},
    time::Duration,
};
use text::Anchor;
use util::rel_path::RelPath;
use worktree::WorktreeSettings;

pub(crate) fn requires_preview(server: &LanguageServer, action: &crate::CodeAction) -> bool {
    if server.name() != crate::java_runtime::JDTLS {
        return false;
    }
    let kind = action.lsp_action.action_kind();
    handles(
        kind.as_ref().map_or("", |kind| kind.as_str()),
        action.lsp_action.title(),
    ) || action.lsp_action.command().is_some_and(|command| {
        command.command.starts_with("java.action.") || command.command == "java.apply.workspaceEdit"
    })
}

pub(crate) fn validate_direct_action(
    server: &LanguageServer,
    action: &crate::CodeAction,
    buffer: &Buffer,
    cx: &App,
) -> Result<()> {
    if server.name() != crate::java_runtime::JDTLS {
        return Ok(());
    }
    const MESSAGE: &str = "Multi-file or resource changes require a Java refactoring preview";
    ensure!(
        !requires_preview(server, action) && action.lsp_action.command().is_none(),
        MESSAGE
    );
    let Some(edit) = action.lsp_action.edit() else {
        return Ok(());
    };
    let path = buffer
        .file()
        .and_then(|file| file.as_local())
        .context(MESSAGE)?
        .abs_path(cx);
    let uri = lsp::Uri::from_file_path(path).ok().context(MESSAGE)?;
    ensure!(
        edit.change_annotations
            .as_ref()
            .is_none_or(|entries| entries.is_empty()),
        MESSAGE
    );
    if let Some(changes) = &edit.changes
        && !changes.is_empty()
    {
        ensure!(
            changes.len() == 1 && changes.contains_key(&uri) && edit.document_changes.is_none(),
            MESSAGE
        );
    }
    if let Some(changes) = &edit.document_changes {
        let document = match changes {
            lsp::DocumentChanges::Edits(edits) if edits.len() == 1 => edits.first(),
            lsp::DocumentChanges::Operations(operations) if operations.len() == 1 => {
                match operations.first() {
                    Some(lsp::DocumentChangeOperation::Edit(document)) => Some(document),
                    _ => None,
                }
            }
            _ => None,
        }
        .context(MESSAGE)?;
        ensure!(
            document.text_document.uri == uri
                && document
                    .edits
                    .iter()
                    .all(|edit| matches!(edit, lsp::Edit::Plain(_))),
            MESSAGE
        );
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JavaOperation {
    Generate,
    ExtractMethod,
    IntroduceVariable,
    IntroduceField,
    IntroduceConstant,
    Inline,
    ChangeSignature,
    Move,
}

impl JavaOperation {
    pub fn label(self) -> &'static str {
        match self {
            Self::Generate => i18n::t("Generate"),
            Self::ExtractMethod => i18n::t("Extract Method"),
            Self::IntroduceVariable => i18n::t("Introduce Variable"),
            Self::IntroduceField => i18n::t("Introduce Field"),
            Self::IntroduceConstant => i18n::t("Introduce Constant"),
            Self::Inline => i18n::t("Inline Refactoring"),
            Self::ChangeSignature => i18n::t("Change Signature"),
            Self::Move => i18n::t("Move"),
        }
    }

    fn kinds(self) -> &'static [&'static str] {
        match self {
            Self::Generate => &["source.generate", "source.overrideMethods"],
            Self::ExtractMethod => &["refactor.extract.function"],
            Self::IntroduceVariable => &["refactor.extract.variable"],
            Self::IntroduceField => &["refactor.extract.field"],
            Self::IntroduceConstant => &["refactor.extract.constant"],
            Self::Inline => &["refactor.inline"],
            Self::ChangeSignature => &["refactor.change.signature"],
            Self::Move => &["refactor.move"],
        }
    }

    fn accepts(self, kind: &str) -> bool {
        self.kinds().iter().any(|prefix| {
            kind == *prefix
                || kind.strip_prefix(prefix).is_some_and(|suffix| {
                    suffix
                        .strip_prefix('.')
                        .is_some_and(|child| !child.is_empty())
                })
        })
    }
}

#[derive(Clone)]
pub enum Invocation {
    Menu,
    Operation(JavaOperation),
    Rename(String),
    Action { kind: String, title: String },
}

pub enum Step {
    Menu(JavaRequest, Vec<Candidate>),
    Input(JavaRequest, Form),
    Preview(Arc<JavaPreview>),
}

pub struct PreviewFile {
    pub old_path: Option<String>,
    pub new_path: Option<String>,
    pub module: Option<String>,
    pub diff: String,
    pub edit_count: usize,
    pub annotations: Vec<String>,
    pub risks: Vec<String>,
    pub test_source: Option<bool>,
    pub first_changed_line: Option<u32>,
}

pub struct JavaPreview {
    pub title: String,
    pub files: Vec<PreviewFile>,
    pub warnings: Vec<String>,
    pub affected_modules: Vec<String>,
    source: Option<PreviewSource>,
    analysis: impact::Revision,
    pub undo: bool,
    #[cfg(test)]
    fail_after: Option<usize>,
    root: Root,
    restore_permissions: Vec<Option<std::fs::Permissions>>,
    changes: Vec<Change>,
    before: Vec<Option<disk::Identity>>,
    documents: BTreeMap<PathBuf, Document>,
    generation: u64,
}

#[derive(Default)]
pub(crate) struct Session {
    generation: u64,
    publication: Option<Publication>,
    last: Option<Arc<transaction::History>>,
}

struct Publication {
    tree: WorktreeId,
    paths: collections::HashSet<Arc<RelPath>>,
    source_changed: bool,
}

impl Session {
    pub(crate) fn is_busy(&self) -> bool {
        self.publication.is_some()
    }

    // The writes in this plan also advance the project's source revision.
    // Changes outside its reserved set can add callers missing from the preview.
    pub(crate) fn source_changed(&mut self, tree: WorktreeId, path: &RelPath) {
        if let Some(publication) = self.publication.as_mut()
            && publication.tree == tree
            && !publication.paths.contains(path)
        {
            publication.source_changed = true;
        }
    }

    pub(crate) fn invalidate(&mut self) {
        self.generation += 1;
        self.last = None;
    }
}

#[derive(Clone)]
struct Root {
    project: WeakEntity<Project>,
    tree: Entity<Worktree>,
    id: WorktreeId,
    path: Arc<Path>,
    server_id: LanguageServerId,
    server: Weak<LanguageServer>,
    java: Option<Arc<JavaProjectSnapshot>>,
    semantic_state: JavaSemanticState,
    checkout: crate::RefactoringRevision,
}

impl Root {
    fn source_root(&self, path: &Path) -> Option<&Path> {
        if path.extension()? != "java" {
            return None;
        }
        let java = self.java.as_ref()?;
        let [owner] = java.owners(path) else {
            return None;
        };
        if owner.kind != JavaPathKind::Root(JavaRootKind::Source) {
            return None;
        }
        let (module, source) = java.source_ownership(path)?;
        let source = source?;
        (source.generated.is_none()
            && source.path.starts_with(&module.directory)
            && source.path != module.directory)
            .then_some(source.path.as_path())
    }

    fn check(&self, project: &Project, cx: &mut App) -> Result<Arc<LanguageServer>> {
        ensure!(
            project.is_local()
                && !project.is_shared()
                && !project.is_read_only(cx)
                && project.worktree_for_id(self.id, cx).as_ref() == Some(&self.tree)
                && self.tree.read(cx).abs_path() == self.path,
            "Java refactoring needs its original trusted local worktree"
        );
        if let Some(reason) = self.checkout.invalid_reason(project, cx) {
            anyhow::bail!(reason);
        }
        let server = project.lsp_store().update(cx, |store, cx| {
            store.trusted_jdt(self.server_id, self.id, cx)
        })?;
        ensure!(
            self.server.ptr_eq(&Arc::downgrade(&server)),
            "JDT LS has restarted"
        );
        ensure!(
            self.semantic_state == project.java_semantic_state(self.id, None),
            "Java project changed. Request another preview"
        );
        Ok(server)
    }

    fn relative(&self, project: &Project, path: &Path, cx: &App) -> Result<Arc<RelPath>> {
        let (owner, relative) = project
            .find_worktree(path, cx)
            .context("Missing refactoring worktree")?;
        ensure!(
            owner == self.tree && !relative.is_empty(),
            "Cannot refactor across worktrees"
        );
        let location = ProjectPath {
            worktree_id: self.id,
            path: relative.clone(),
        };
        let settings = WorktreeSettings::get(Some((&location).into()), cx);
        let tree = self.tree.read(cx);
        ensure!(
            !settings.is_path_excluded(&relative)
                && !relative
                    .ancestors()
                    .any(|path| crate::project_view::entry_is_read_only(self.id, path, cx))
                && !settings.is_path_private(&relative)
                && !settings.is_path_hidden(&relative)
                && !tree.snapshot().is_path_ignored(&relative)
                && relative
                    .ancestors()
                    .all(
                        |ancestor| tree.entry_for_path(ancestor).is_none_or(|entry| !entry
                            .is_private
                            && !entry.is_external
                            && !entry.is_ignored
                            && !entry.is_hidden
                            && entry.canonical_path.is_none())
                    ),
            "Private, excluded, linked or read-only refactoring target"
        );
        // Inside a known source root these names are ordinary Java packages.
        // An ambiguous or missing import still needs the conservative fallback.
        let before_packages = self
            .source_root(path)
            .unwrap_or(path)
            .strip_prefix(&self.path)?;
        ensure!(
            !project.is_generated_java(path)
                && !before_packages.components().any(|part| matches!(
                    part.as_os_str().to_str(),
                    Some("target" | "build" | "out")
                ))
                && !relative.components().any(|name| matches!(
                    name,
                    "generated-sources"
                        | "generated-test-sources"
                        | "generated-resources"
                        | "generated-test-resources"
                        | "node_modules"
                )),
            "Generated files cannot be refactored"
        );
        if let Some(java) = &self.java {
            ensure!(
                !java.modules().any(|module| module
                    .output
                    .as_ref()
                    .is_some_and(|output| path.starts_with(output))
                    || module.roots.iter().any(|root| root
                        .output
                        .as_ref()
                        .is_some_and(|output| path.starts_with(output)))),
                "Generated or compiled refactoring target"
            );
        }
        Ok(relative)
    }
}

#[derive(Clone)]
struct Document {
    buffer: Entity<Buffer>,
    version: clock::Global,
    lsp_version: Option<i32>,
    entry: Option<worktree::ProjectEntryId>,
    saved_mtime: Option<fs::MTime>,
    line_ending: text::LineEnding,
    encoding: &'static encoding_rs::Encoding,
    has_bom: bool,
}

impl Document {
    fn capture(
        project: &Project,
        buffer: Entity<Buffer>,
        server: LanguageServerId,
        cx: &App,
    ) -> Self {
        let document = buffer.read(cx);
        let version = document.version();
        let lsp_version = project
            .lsp_store()
            .read(cx)
            .current_document_version(document, server);
        Self {
            entry: worktree::File::from_dyn(document.file()).and_then(|file| file.entry_id),
            saved_mtime: document.saved_mtime(),
            line_ending: document.line_ending(),
            encoding: document.encoding(),
            has_bom: document.has_bom(),
            buffer,
            version,
            lsp_version,
        }
    }

    fn unchanged(&self, buffer: &Buffer) -> bool {
        buffer.version() == self.version
            && buffer.saved_mtime() == self.saved_mtime
            && buffer.line_ending() == self.line_ending
            && buffer.encoding() == self.encoding
            && buffer.has_bom() == self.has_bom
            && worktree::File::from_dyn(buffer.file()).and_then(|file| file.entry_id) == self.entry
    }

    fn check(&self, project: &Project, server: LanguageServerId, cx: &App) -> Result<()> {
        let buffer = self.buffer.read(cx);
        ensure!(
            !buffer.read_only()
                && !buffer.has_conflict()
                && !buffer.is_dirty()
                && self.unchanged(buffer)
                && buffer.file().is_some_and(|file| file.disk_state().exists())
                && self.lsp_version.is_none_or(|version| project
                    .lsp_store()
                    .read(cx)
                    .is_current_document_version(buffer, server, version)),
            "A Java refactoring target changed or is not saved. Save and request another preview"
        );
        Ok(())
    }
}

#[derive(Clone)]
pub struct JavaRequest {
    root: Root,
    source: Document,
    target: PreviewSource,
    analysis: impact::Revision,
    symbol: JavaSymbol,
    snapshot: worktree::Snapshot,
    started: std::time::SystemTime,
    opened: Arc<BTreeMap<PathBuf, Document>>,
    params: lsp::CodeActionParams,
    timeout: Duration,
    title: String,
    generation: u64,
}

struct Rename;
impl lsp::request::Request for Rename {
    type Params = lsp::RenameParams;
    type Result = Option<Value>;
    const METHOD: &'static str = lsp::request::Rename::METHOD;
}

impl Project {
    pub fn is_java_refactoring(&self, action: &crate::CodeAction, cx: &App) -> bool {
        self.lsp_store()
            .read(cx)
            .language_server_for_id(action.server_id)
            .is_some_and(|server| requires_preview(&server, action))
    }

    pub fn java_refactor(
        &self,
        buffer: Entity<Buffer>,
        range: Range<Anchor>,
        server: Option<LanguageServerId>,
        invocation: Invocation,
        cx: &mut Context<Self>,
    ) -> Task<Result<Step>> {
        let request = JavaRequest::new(self, buffer, range, server, cx);
        cx.spawn(async move |_, cx| {
            let mut request = request?;
            request.target.invocation = invocation.clone();
            if let Invocation::Operation(operation) = invocation {
                request.params.context.only = Some(
                    operation
                        .kinds()
                        .iter()
                        .map(|kind| lsp::CodeActionKind::new(kind))
                        .collect(),
                );
            }
            if let Invocation::Rename(new_name) = invocation {
                return request.rename(new_name, cx).await;
            }
            let server = request.current(cx)?;
            let mut candidates = actions::list(&server, &request.params, request.timeout).await?;
            request.current(cx)?;
            if let Invocation::Operation(operation) = invocation {
                // Some JDT versions return sibling actions even with context.only.
                // A direct shortcut must never resolve one of those by title.
                candidates
                    .retain(|candidate| candidate.enabled() && operation.accepts(&candidate.kind));
                if operation != JavaOperation::Generate && candidates.len() == 1 {
                    return request
                        .resolve(candidates.pop().context("Missing Java operation")?, cx)
                        .await;
                }
            }
            if let Invocation::Action { kind, title } = invocation {
                candidates.retain(|candidate| candidate.kind == kind && candidate.title == title);
                ensure!(
                    candidates.len() == 1,
                    "JDT LS action changed or is ambiguous. Refresh Java refactorings"
                );
                return request
                    .resolve(candidates.pop().context("Missing JDT LS action")?, cx)
                    .await;
            }
            Ok(Step::Menu(request, candidates))
        })
    }

    pub fn java_undo_preview(&self, cx: &mut Context<Self>) -> Task<Result<Step>> {
        let previous = self.java_refactoring.last.clone();
        cx.spawn(async move |_, cx| {
            let previous = previous.context("No Java refactoring to undo in this project")?;
            previous
                .inverse(cx)
                .await
                .map(|preview| Step::Preview(Arc::new(preview)))
        })
    }
}

impl JavaRequest {
    async fn rename(self, new_name: String, cx: &mut AsyncApp) -> Result<Step> {
        let server = self.current(cx)?;
        let name = self.symbol.spelling();
        ensure!(
            !new_name.is_empty()
                && new_name.len() <= 512
                && new_name
                    .chars()
                    .all(|character| character.is_alphanumeric() || matches!(character, '_' | '$'))
                && !new_name
                    .chars()
                    .next()
                    .is_some_and(|character| character.is_numeric())
                && new_name != name,
            "Enter a different Java identifier"
        );
        let position = lsp::TextDocumentPositionParams {
            text_document: self.params.text_document.clone(),
            position: self.params.range.start,
        };
        ensure!(
            matches!(&server.capabilities().rename_provider,Some(lsp::OneOf::Right(options)) if options.prepare_provider==Some(true)),
            "JDT LS cannot prepare this rename"
        );
        let prepared = server
            .request::<lsp::request::PrepareRenameRequest>(position.clone(), self.timeout)
            .await
            .into_response()?
            .context("JDT LS rejected the selected declaration")?;
        match prepared {
            lsp::PrepareRenameResponse::Range(range)
            | lsp::PrepareRenameResponse::RangeWithPlaceholder { range, .. } => ensure!(
                range.start <= position.position && position.position < range.end,
                "The rename location changed"
            ),
            lsp::PrepareRenameResponse::DefaultBehavior { default_behavior } => {
                ensure!(default_behavior, "JDT LS cannot safely rename this symbol")
            }
        }
        self.current(cx)?;
        let edit = server
            .request::<Rename>(
                lsp::RenameParams {
                    text_document_position: position,
                    new_name: new_name.clone(),
                    work_done_progress_params: Default::default(),
                },
                self.timeout,
            )
            .await
            .into_response()?
            .context("JDT LS did not return rename edits")?;
        let Step::Preview(preview) = self
            .preview(format!("{name} → {new_name}"), edit, cx)
            .await?
        else {
            anyhow::bail!("Incomplete Java rename")
        };
        let source = self
            .symbol
            .uri()
            .to_file_path()
            .map_err(|_| anyhow::anyhow!("Missing Java document"))?;
        ensure!(
            preview
                .changes
                .iter()
                .any(|change| change.old_path.as_ref() == Some(&source)),
            "JDT LS omitted the selected document"
        );
        for change in &preview.changes {
            let old = change
                .old_path
                .as_ref()
                .context("Unexpected file creation during rename")?;
            let new = change
                .new_path
                .as_ref()
                .context("Unexpected deletion during rename")?;
            // With resource operations disabled JDT LS can still return text edits for
            // a public type. Applying those leaves the file under its previous name.
            if old.file_stem().is_some_and(|stem| stem == name)
                && old.extension().is_some_and(|ext| ext == "java")
            {
                ensure!(
                    *new == old.with_file_name(format!("{new_name}.java")),
                    "JDT LS omitted or mismatched the Java file rename"
                );
            } else {
                ensure!(old == new, "Unexpected resource move during Java rename");
            }
        }
        Ok(Step::Preview(preview))
    }

    fn new(
        project: &Project,
        buffer: Entity<Buffer>,
        range: Range<Anchor>,
        server_id: Option<LanguageServerId>,
        cx: &mut Context<Project>,
    ) -> Result<Self> {
        ensure!(
            !project.java_refactoring.is_busy(),
            "A Java refactoring is already running"
        );
        let symbol = project.java_symbol(buffer.clone(), range.start, cx)?;
        ensure!(
            server_id.is_none_or(|id| id == symbol.server_id()),
            "Java server changed"
        );
        let server = symbol.current_server(project, cx)?;
        let path = symbol
            .uri()
            .to_file_path()
            .map_err(|_| anyhow::anyhow!("Cannot edit Java library classes"))?;
        let tree = project
            .worktree_for_id(symbol.worktree_id(), cx)
            .context("Missing Java worktree")?;
        let semantic_state = project.java_semantic_state(symbol.worktree_id(), None);
        let java = match semantic_state {
            JavaSemanticState::Untracked => None,
            JavaSemanticState::Ready(version) if version.server == symbol.server_id() => Some(
                project
                    .java_project(version.tree)
                    .and_then(|state| state.snapshot())
                    .context("Missing Java import")?
                    .clone(),
            ),
            JavaSemanticState::Ready(_) | JavaSemanticState::Ambiguous => {
                anyhow::bail!("Ambiguous Java project import")
            }
            _ => anyhow::bail!("Wait for Java project import before refactoring"),
        };
        let root = Root {
            project: cx.weak_entity(),
            path: tree.read(cx).abs_path(),
            id: symbol.worktree_id(),
            checkout: project
                .refactoring_revision(symbol.worktree_id(), cx)
                .context("Java refactoring needs its original trusted local worktree")?,
            tree: tree.clone(),
            server_id: symbol.server_id(),
            server: Arc::downgrade(&server),
            java,
            semantic_state,
        };
        root.check(project, cx)?;
        root.relative(project, &path, cx)?;
        let source = Document::capture(project, buffer.clone(), symbol.server_id(), cx);
        source.check(project, symbol.server_id(), cx)?;
        ensure!(
            source.lsp_version.is_some() && range.end.is_valid(buffer.read(cx).as_text_snapshot()),
            "Java document is not synchronized with JDT LS"
        );
        let document = buffer.read(cx);
        let params = GetCodeActions {
            range: range.clone(),
            kinds: None,
            jdt_tags: project.lsp_store().read(cx).jdt_code_action_tags(document),
        }
        .to_lsp(&path, document, &server, cx)?;
        let opened = project
            .buffer_store()
            .read(cx)
            .buffers()
            .filter_map(|buffer| {
                let path = buffer.read(cx).file()?.as_local()?.abs_path(cx);
                path.starts_with(&root.path).then(|| {
                    (
                        path.to_path_buf(),
                        Document::capture(project, buffer, symbol.server_id(), cx),
                    )
                })
            })
            .collect();
        let target = PreviewSource {
            location: ProjectPath {
                worktree_id: root.id,
                path: root.relative(project, &path, cx)?,
            },
            document: source.clone(),
            range,
            position: params.range.start,
            invocation: Invocation::Menu,
        };
        Ok(Self {
            target,
            analysis: impact::Revision::capture(project, root.id),
            root,
            symbol,
            source,
            params,
            started: std::time::SystemTime::now(),
            snapshot: tree.read(cx).snapshot(),
            opened: Arc::new(opened),
            timeout: ProjectSettings::get_global(cx)
                .global_lsp_settings
                .get_request_timeout(),
            title: String::new(),
            generation: project.java_refactoring.generation,
        })
    }

    fn current(&self, cx: &mut AsyncApp) -> Result<Arc<LanguageServer>> {
        self.root.project.update(cx, |project, cx| {
            ensure!(
                !project.java_refactoring.is_busy()
                    && project.java_refactoring.generation == self.generation,
                "Java refactoring has been superseded"
            );
            ensure!(
                self.analysis == impact::Revision::capture(project, self.root.id),
                "Java project changed. Request another preview"
            );
            self.source.check(project, self.root.server_id, cx)?;
            self.symbol.current_server(project, cx)?;
            self.root.check(project, cx)
        })?
    }

    pub fn title(&self) -> &str {
        &self.title
    }

    pub fn choose(&self, candidate: Candidate, cx: &mut App) -> Task<Result<Step>> {
        let request = self.clone();
        cx.spawn(async move |cx| request.resolve(candidate, cx).await)
    }

    async fn resolve(mut self, candidate: Candidate, cx: &mut AsyncApp) -> Result<Step> {
        let server = self.current(cx)?;
        self.title = candidate.title.clone();
        self.target.invocation = Invocation::Action {
            kind: candidate.kind.clone(),
            title: candidate.title.clone(),
        };
        let resolution = actions::resolve(&server, &self.params, &candidate, self.timeout).await?;
        self.current(cx)?;
        match resolution {
            actions::Resolution::Edit(edit) => self.preview(self.title.clone(), edit, cx).await,
            actions::Resolution::Form(form) => Ok(Step::Input(self, form)),
        }
    }

    pub fn submit(
        &self,
        form: Form,
        values: Vec<String>,
        selected: Vec<usize>,
        cx: &mut App,
    ) -> Task<Result<Step>> {
        let request = self.clone();
        cx.spawn(async move |cx| {
            let server = request.current(cx)?;
            let edit = actions::submit(
                &server,
                &request.params,
                &form,
                values,
                selected,
                request.timeout,
            )
            .await?;
            let title = form
                .signature()
                .map(SignatureDraft::preview)
                .unwrap_or_else(|| request.title.clone());
            request.preview(title, edit, cx).await
        })
    }
}

impl JavaRequest {
    async fn preview(&self, title: String, edit: Value, cx: &mut AsyncApp) -> Result<Step> {
        self.current(cx)?;
        let root = self.root.path.clone();
        let plan = cx
            .background_spawn(async move { Plan::parse(&root, edit) })
            .await?;
        let paths = plan.paths().map(Path::to_path_buf).collect::<Vec<_>>();
        let (fs, documents) = self.root.project.update(cx, |project, cx| {
            let mut documents = BTreeMap::new();
            for path in &paths {
                let relative = self.root.relative(project, path, cx)?;
                if let Some(document) = self.opened.get(path) {
                    document.check(project, self.root.server_id, cx)?;
                    documents.insert(path.clone(), document.clone());
                } else if let Some(buffer) = project.get_open_buffer(
                    &ProjectPath {
                        worktree_id: self.root.id,
                        path: relative,
                    },
                    cx,
                ) {
                    let document = Document::capture(project, buffer, self.root.server_id, cx);
                    document.check(project, self.root.server_id, cx)?;
                    documents.insert(path.clone(), document);
                }
            }
            anyhow::Ok((project.fs().clone(), documents))
        })??;
        let versions = documents
            .iter()
            .map(|(path, document)| (path.clone(), document.lsp_version))
            .collect::<BTreeMap<_, _>>();
        let root = self.root.path.clone();
        let snapshot = self.snapshot.clone();
        let started = self.started;
        let (changes, before) = cx
            .background_spawn(async move {
                let mut inputs = BTreeMap::new();
                let mut files = BTreeMap::new();
                let mut identities = BTreeSet::new();
                let mut size = 0;
                for path in paths {
                    let relative =
                        RelPath::new(path.strip_prefix(&root)?, path::PathStyle::local())?;
                    let entry = snapshot.entry_for_path(&relative);
                    if let Some((text, identity)) = disk::read(fs.as_ref(), &root, &path).await? {
                        if let Some(entry) = entry {
                            ensure!(
                                entry.inode == identity.inode
                                    && entry.mtime == Some(identity.mtime),
                                "A refactoring file changed during the JDT LS request"
                            );
                        } else {
                            ensure!(
                                identity.mtime.timestamp_for_user() <= started,
                                "A target was created or changed during the request"
                            );
                        }
                        ensure!(
                            identity.inode == 0 || identities.insert(identity.inode),
                            "Duplicate refactoring file identity"
                        );
                        size += text.len();
                        ensure!(
                            size <= 32 * 1024 * 1024,
                            "Java refactoring preview too large"
                        );
                        inputs.insert(
                            path.clone(),
                            Input {
                                text,
                                version: versions.get(&path).copied().flatten(),
                            },
                        );
                        files.insert(path, identity);
                    } else {
                        ensure!(
                            entry.is_none() && !versions.contains_key(&path),
                            "Missing or unsaved refactoring target"
                        );
                    }
                }
                let mut changes = plan.build(&inputs)?;
                changes.retain(|change| {
                    change.old_path != change.new_path || change.before != change.after
                });
                ensure!(!changes.is_empty(), "JDT LS did not provide any changes");
                let before = changes
                    .iter()
                    .map(|change| {
                        change
                            .old_path
                            .as_deref()
                            .and_then(|path| files.remove(path))
                    })
                    .collect::<Vec<_>>();
                anyhow::Ok((changes, before))
            })
            .await?;
        self.current(cx)?;
        let source = self
            .symbol
            .uri()
            .to_file_path()
            .map_err(|_| anyhow::anyhow!("Expected a local Java source"))?;
        ensure!(
            changes
                .iter()
                .any(|change| change.old_path.as_deref().is_some_and(|path| path
                    .extension()
                    .is_some_and(|extension| extension == "java"))),
            "Missing Java source edits"
        );
        let mut preview = JavaPreview::new(
            self.root.clone(),
            title,
            changes,
            before,
            self.generation,
            false,
            cx,
        )
        .await?;
        preview.source = Some(self.target.clone());
        preview.documents = documents;
        preview
            .documents
            .entry(source)
            .or_insert_with(|| self.source.clone());
        self.current(cx)?;
        self.root
            .project
            .update(cx, |project, cx| preview.validate(project, cx))??;
        Ok(Step::Preview(Arc::new(preview)))
    }
}

impl JavaPreview {
    async fn new(
        root: Root,
        title: String,
        changes: Vec<Change>,
        before: Vec<Option<disk::Identity>>,
        generation: u64,
        undo: bool,
        cx: &mut AsyncApp,
    ) -> Result<Self> {
        let java = root.java.clone();
        let base = root.path.clone();
        let inputs = root
            .project
            .read_with(cx, |project, cx| {
                impact::Inputs::capture(project, root.id, &changes, cx)
            })?
            .context("Missing refactoring worktree")?;
        let analysis = inputs.revision.clone();
        let (files, changes, affected_modules, warnings) = cx
            .background_spawn(async move {
                let mut files = Vec::with_capacity(changes.len());
                for change in &changes {
                    let display = |path: &Path| {
                        path.strip_prefix(&base)
                            .ok()
                            .map(|path| path.display().to_string())
                    };
                    let path = change
                        .old_path
                        .as_deref()
                        .or(change.new_path.as_deref())
                        .context("Missing refactoring target")?;
                    let module = java.as_ref().and_then(|java| {
                        let [owner] = java.owners(path) else {
                            return None;
                        };
                        let module = java.module(&owner.module)?;
                        module.name.clone().or_else(|| display(&module.directory))
                    });
                    let mut diff = language::unified_diff(&change.before, &change.after);
                    if change.before.ends_with('\n') != change.after.ends_with('\n') {
                        diff.push_str(if change.after.ends_with('\n') {
                            "\n+ ⏎\n"
                        } else {
                            "\n- ⏎\n"
                        });
                    }
                    ensure!(
                        change.before == change.after || !diff.is_empty(),
                        "Java line ending changes cannot be previewed"
                    );
                    files.push(PreviewFile {
                        old_path: change.old_path.as_deref().and_then(display),
                        new_path: change.new_path.as_deref().and_then(display),
                        diff,
                        module,
                        edit_count: change.edit_count,
                        annotations: change.annotations.clone(),
                        risks: Vec::new(),
                        test_source: java.as_ref().and_then(|model| {
                            model.source_ownership(path)?.1.map(|root| root.test)
                        }),
                        first_changed_line: first_changed_line(&change.before, &change.after),
                    });
                }
                let (affected_modules, warnings) =
                    inputs.analyze(&base, java.as_deref(), &changes, &mut files);
                anyhow::Ok((files, changes, affected_modules, warnings))
            })
            .await?;
        Ok(Self {
            title,
            files,
            warnings,
            affected_modules,
            source: None,
            analysis,
            undo,
            root,
            #[cfg(test)]
            fail_after: None,
            changes,
            before,
            generation,
            documents: BTreeMap::new(),
            restore_permissions: Vec::new(),
        })
    }

    fn validate(&self, project: &Project, cx: &mut App) -> Result<()> {
        ensure!(
            self.generation == project.java_refactoring.generation,
            "This preview has expired"
        );
        self.root.check(project, cx)?;
        ensure!(
            self.analysis == impact::Revision::capture(project, self.root.id),
            "Java project changed. Request another preview"
        );
        for (path, document) in &self.documents {
            let relative = self.root.relative(project, path, cx)?;
            ensure!(
                project
                    .get_open_buffer(
                        &ProjectPath {
                            worktree_id: self.root.id,
                            path: relative
                        },
                        cx
                    )
                    .as_ref()
                    == Some(&document.buffer),
                "Refactoring file was moved or closed"
            );
            document.check(project, self.root.server_id, cx)?;
        }
        for change in &self.changes {
            if let Some(source) = change.old_path.as_deref()
                && let Some(document) = self.documents.get(source)
            {
                ensure!(
                    change.new_path.is_some(),
                    "Close a file before removing it in a Java refactoring"
                );
                ensure!(
                    document.buffer.read(cx).text() == change.before.replace("\r\n", "\n"),
                    "Buffer and disk contents differ"
                );
            }
            for path in change.old_path.iter().chain(&change.new_path) {
                let relative = self.root.relative(project, path, cx)?;
                ensure!(
                    self.documents.contains_key(path)
                        || project
                            .get_open_buffer(
                                &ProjectPath {
                                    worktree_id: self.root.id,
                                    path: relative
                                },
                                cx
                            )
                            .is_none(),
                    "A file was opened after preview. Refresh the refactoring"
                );
            }
        }
        Ok(())
    }
}

fn first_changed_line(before: &str, after: &str) -> Option<u32> {
    if before == after {
        return None;
    }
    let common = before
        .split_inclusive('\n')
        .zip(after.split_inclusive('\n'))
        .take_while(|(old, new)| old == new)
        .count();
    u32::try_from(common).ok()?.checked_add(1)
}

#[cfg(test)]
mod tests;
